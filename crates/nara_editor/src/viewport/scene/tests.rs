use std::{error::Error as _, fs};

use nara_asset::{AssetScanMode, AssetSourcePath, image::ImageImportError};
use nara_core::vfs::VfsPath;
use nara_editor_core::viewport::{PanelPoint, PanelSize, WorldPoint};
use nara_render_2d::material::SpriteMaterialAssetError;
use nara_scene::authoring::SceneAssetRecord;

use super::*;

const PNG: &[u8] = &[
    0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f, 0x15, 0xc4,
    0x89, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0x68, 0x70, 0x50, 0xf8,
    0x0f, 0x00, 0x04, 0x04, 0x01, 0xe0, 0xf2, 0xeb, 0x80, 0xf9, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45,
    0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
];

fn entity_id(suffix: u16) -> EntityUuid {
    format!("80b87da8-b82a-4a5f-90d0-ab6ea377{suffix:04x}")
        .parse()
        .unwrap()
}

fn asset_id(suffix: u16) -> AssetId {
    format!("0193a100-1111-7000-8000-00000000{suffix:04x}")
        .parse()
        .unwrap()
}

fn document(entities: Vec<SceneEntity>) -> SceneDocument {
    let mut document = SceneDocument::new("3a66a71f-f13a-4d5b-8c0c-b561f7838373".parse().unwrap());
    document.entities = entities;
    document
}

#[test]
fn loop_end_pose_and_restore_use_the_expanded_prefab_child() {
    use nara_editor_core::{
        EditorDocument, EditorRegistry, EditorSession, animation_timeline::PropertyAnimationClip,
    };
    let (_tmp, ws) = crate::workspace::fixture();
    let [root, local, authored] = [1, 2, 3].map(entity_id);
    let mut child = SceneEntity::new(authored, "Child");
    child.parent = Some(local);
    child.set(&Transform2d::IDENTITY).unwrap();
    let mut player = SceneEntity::new(local, "Local");
    player
        .set(&nara_scene::components::AnimationSource { clip: asset_id(2) })
        .unwrap();
    let mut prefab = document(vec![player, child]);
    prefab.id = "3a66a71f-f13a-4d5b-8c0c-b561f7838374".parse().unwrap();
    let mut mount = SceneEntity::new(root, "Instance");
    mount.prefab = Some(nara_scene::authoring::PrefabInstance::new(asset_id(1)));
    let mut session = EditorSession::new(
        EditorDocument::new(document(vec![mount])).unwrap(),
        EditorRegistry::default(),
    );
    session
        .set_prefabs(BTreeMap::from([(asset_id(1), prefab)]))
        .unwrap();
    let doc = session.preview_scene();
    let resolved = doc.animation_targets.resolve(root, authored);
    assert_ne!(resolved, authored);
    let mut scene = PreviewScene::new().unwrap();
    scene
        .install_document(doc, Some(&PreviewAssets::default()))
        .unwrap();
    let clip=PropertyAnimationClip::from_ron(&format!(r#"(duration_ns:1000000000, mode:Loop,tracks:[(target_child:Some("{authored}"),component:"nara.Transform2d",path:"rotation",keyframes:[(time_ns:0,value:F32(0.0)),(time_ns:1000000000,value:F32(1.0))])])"#)).unwrap();
    let stamp = crate::workspace::PreviewStamp {
        document: session.stamp(),
        ..ws.preview_revision()
    };
    let rotation = |s: &PreviewScene| {
        s.runtime
            .world()
            .get::<Transform2d>(s.entities[&resolved])
            .unwrap()
            .rotation
    };
    scene
        .preview_animation(&session, stamp, Some((root, &clip, clip.duration())))
        .unwrap();
    assert_eq!(rotation(&scene), 1.);
    scene.preview_animation(&session, stamp, None).unwrap();
    assert_eq!(rotation(&scene), 0.);
}

fn sprite_entity(id: EntityUuid, layer: i32, image: Option<AssetId>) -> SceneEntity {
    let mut entity = SceneEntity::new(id, "Sprite");
    entity
        .set(&SpriteSource {
            size: Vec2::splat(20.0),
            layer,
            image,
            ..SpriteSource::default()
        })
        .unwrap();
    entity
}

fn write_sidecar(root: &Path, path: &str, id: AssetId, importer: &str) {
    fs::write(
        root.join(format!("{path}.meta")),
        format!(r#"AssetMeta(id:"{id}",importer:"{importer}",settings:())"#),
    )
    .unwrap();
}

fn write_image(root: &Path, path: &str, id: AssetId, bytes: &[u8]) {
    let image = root.join(path);
    fs::create_dir_all(image.parent().unwrap()).unwrap();
    fs::write(image, bytes).unwrap();
    write_sidecar(root, path, id, "nara.image");
}

fn scan(root: &Path) -> ProjectAssetDatabase {
    ProjectAssetDatabase::scan(
        root,
        &[AssetSourcePath::new("assets").unwrap()],
        AssetScanMode::ReadOnly,
    )
    .unwrap()
}

#[test]
fn visibility_patches_only_changed_entities_and_restores_authored_policy() {
    let mut rows: Vec<_> = (1..=500)
        .map(|i| sprite_entity(entity_id(i), 0, None))
        .collect();
    rows[1].set(&Visibility::Visible).unwrap();
    rows[2].set(&Visibility::Hidden).unwrap();
    rows[3].parent = Some(entity_id(1));
    let document = document(rows);
    let mut scene = PreviewScene::new().unwrap();
    scene.set_document(&document, None).unwrap();
    let initial = scene.full_rebuilds;
    let entities = scene.entities.clone();
    for (index, policy) in [
        (1, Visibility::Inherited),
        (2, Visibility::Visible),
        (3, Visibility::Hidden),
    ] {
        let id = entity_id(index);
        let entity = entities[&id];
        assert!(!scene.sync_hidden(&[id].into()).unwrap());
        assert_eq!(
            scene.world().get::<Visibility>(entity),
            Some(&Visibility::Hidden)
        );
        if index == 1 {
            assert!(
                !scene
                    .world()
                    .get::<InheritedVisibility>(entities[&entity_id(4)])
                    .unwrap()
                    .get()
            );
        }
        assert!(!scene.sync_hidden(&Default::default()).unwrap());
        assert_eq!(scene.world().get::<Visibility>(entity), Some(&policy));
        assert_eq!(scene.entities, entities);
        assert_eq!(scene.full_rebuilds, initial);
    }
}

#[test]
fn offscreen_scene_bounds_are_available_before_the_first_render() {
    let mut sprite = sprite_entity(entity_id(1), 0, None);
    sprite
        .set(&Transform2d::from_xy(12_000.0, -8_000.0))
        .unwrap();
    let mut hidden = sprite_entity(entity_id(2), 0, None);
    hidden.set(&Visibility::Hidden).unwrap();
    let mut scene = PreviewScene::new().unwrap();
    scene
        .set_document(&document(vec![sprite, hidden]), None)
        .unwrap();

    let expected = Some([Vec2::new(11_990.0, -8_010.0), Vec2::new(12_010.0, -7_990.0)]);
    assert_eq!(scene.scene_bounds(&[]), expected);
    assert_eq!(scene.scene_bounds(&[entity_id(1)]), expected);
    assert_eq!(scene.scene_bounds(&[entity_id(2)]), None);
}

#[test]
fn picks_follow_the_renderer_and_reparenting_preserves_surviving_entities() {
    let parent_id = entity_id(1);
    let front_id = entity_id(2);
    let back_id = entity_id(3);
    let hidden_id = entity_id(4);
    let mut parent = SceneEntity::new(parent_id, "Hidden parent");
    let parent_transform = Transform2d {
        translation: Vec2::new(3.0, 2.0),
        rotation: 0.3,
        scale: Vec2::new(2.0, 1.0),
        z: 4.0,
    };
    parent.set(&parent_transform).unwrap();
    parent.set(&Visibility::Hidden).unwrap();
    let mut front = sprite_entity(front_id, 0, None);
    front.parent = Some(parent_id);
    front.set(&Visibility::Visible).unwrap();
    front
        .set(&ColliderSource {
            radius: Some(2.0),
            ..ColliderSource::default()
        })
        .unwrap();
    let mut back = sprite_entity(back_id, 0, None);
    back.set(&Transform2d {
        z: 1.0,
        ..Transform2d::IDENTITY
    })
    .unwrap();
    let mut hidden = sprite_entity(hidden_id, 10, None);
    hidden.parent = Some(parent_id);
    hidden.set(&ColliderSource::default()).unwrap();
    let mut document = document(vec![front, parent, back, hidden]);
    let mut scene = PreviewScene::new().unwrap();
    scene.set_document(&document, None).unwrap();
    assert_eq!(
        scene.world_affine(front_id),
        Some(parent_transform.affine())
    );
    assert_eq!(
        scene.world_affine(parent_id),
        Some(parent_transform.affine())
    );
    assert_eq!(scene.selection_quad(hidden_id), None);

    let mut overlay = OverlayFrame::default();
    let stroke = OverlayStroke::new(Color::WHITE, 1.0);
    scene.append_colliders(&mut overlay, stroke);
    // Authoritative `resolve_authored_collider` bakes only the entity's local scale,
    // matching `nara_physics2d` runtime hydration and `nara_project` spatial inspection.
    assert!(
        matches!(overlay.primitives.as_slice(), [OverlayPrimitive::Circle { center, radius, .. }]
            if *center == parent_transform.translation && (*radius - 2.0).abs() < 1e-6)
    );

    let camera = ViewportCamera2D::new(
        PanelSize::new(80.0, 60.0).unwrap(),
        WorldPoint(Vec2::ZERO),
        1.0,
    )
    .unwrap();
    let extent = Extent2d::new(80, 60).unwrap();
    scene.render_input(camera, extent).unwrap();
    let mut picks = Vec::new();
    scene.collect_picks(&mut picks);
    assert_eq!(
        picks.iter().map(|pick| pick.entity()).collect::<Vec<_>>(),
        [back_id, front_id]
    );
    let center = PanelPoint(Vec2::new(40.0, 30.0));
    assert_eq!(camera.pick(center, &picks), Some(front_id));

    let front_entity = scene.entities[&front_id];
    document
        .entities
        .retain(|row| row.id != parent_id && row.id != hidden_id);
    document.entities[0].parent = None;
    scene.set_document(&document, None).unwrap();
    assert_eq!(scene.entities[&front_id], front_entity);
    assert_eq!(scene.world_affine(parent_id), None);
    assert_eq!(scene.world_affine(front_id), Some(Affine2::IDENTITY));
    assert_eq!(scene.world_affine(hidden_id), None);
    scene.collect_picks(&mut picks);
    assert_eq!(camera.pick(center, &picks), Some(back_id));
}

#[test]
fn image_ids_share_residency_and_bad_edits_leave_the_preview_intact() {
    let directory = tempfile::tempdir().unwrap();
    let first_image = asset_id(1);
    let other_image = asset_id(2);
    let missing_image = asset_id(3);
    write_image(directory.path(), "assets/sprite.png", first_image, PNG);
    write_image(
        directory.path(),
        "assets/invalid.png",
        other_image,
        b"not a PNG",
    );
    let source = DirAssetSource::new(directory.path()).unwrap();
    let database = scan(directory.path());
    let assets = Some((&source, &database));
    let first_id = entity_id(1);
    let second_id = entity_id(2);
    let mut document = document(vec![
        sprite_entity(first_id, 0, Some(first_image)),
        sprite_entity(second_id, 0, Some(first_image)),
    ]);
    document.assets.insert(
        "unregistered".into(),
        SceneAssetRecord {
            id: missing_image,
            hint: VfsPath::new("sprite.png").unwrap(),
        },
    );
    let mut scene = PreviewScene::new().unwrap();
    scene.set_document(&document, assets).unwrap();
    let handle = scene.images[&first_image].handle;
    assert_eq!(scene.images.len(), 1);
    let world = scene.runtime.world();
    for id in [first_id, second_id] {
        let sprite = world.get::<Sprite>(scene.entities[&id]).unwrap();
        assert_eq!(
            sprite.material.texture,
            Some(nara_asset::TextureRef::Image(
                nara_asset::AssetSlot::Handle(handle)
            ))
        );
    }
    let initial_frame = world.resource::<RealTime>().frame;

    document.entities[0]
        .set(&Transform2d::from_xy(4.0, 7.0))
        .unwrap();
    document.entities[1] = sprite_entity(second_id, 0, Some(missing_image));
    assert!(matches!(
        scene.set_document(&document, assets),
        Err(ViewportError::MissingImageAsset { id }) if id == missing_image
    ));
    document.entities[1] = sprite_entity(second_id, 0, Some(other_image));
    let error = scene.set_document(&document, assets).unwrap_err();
    assert!(
        matches!(&error, ViewportError::DecodeImage(details) if details.path == "assets/invalid.png")
    );
    assert!(error.source().unwrap().is::<ImageImportError>());
    let invalid_path = directory.path().join("assets/invalid.png");
    fs::write(&invalid_path, PNG).unwrap();
    const IMAGE_LIMIT: u64 = 16 * 1024 * 1024;
    fs::OpenOptions::new()
        .write(true)
        .open(&invalid_path)
        .unwrap()
        .set_len(IMAGE_LIMIT + 1)
        .unwrap();
    assert!(matches!(
        scene.set_document(&document, assets),
        Err(ViewportError::SourceTooLarge { path, limit: IMAGE_LIMIT }) if path == "assets/invalid.png"
    ));
    assert_eq!(scene.images[&first_image].handle, handle);
    assert_eq!(
        scene.runtime.world().resource::<RealTime>().frame,
        initial_frame
    );
    assert_eq!(scene.world_affine(first_id), Some(Affine2::IDENTITY));
    assert!(scene.selection_quad(second_id).is_some());

    fs::write(invalid_path, PNG).unwrap();
    scene.set_document(&document, assets).unwrap();
    assert_ne!(scene.images[&other_image].handle, handle);
    assert_eq!(scene.images[&first_image].handle, handle);

    let other_directory = tempfile::tempdir().unwrap();
    write_image(
        other_directory.path(),
        "assets/sprite.png",
        first_image,
        PNG,
    );
    let other_source = DirAssetSource::new(other_directory.path()).unwrap();
    let other_database = scan(other_directory.path());
    document.entities.pop();
    scene
        .set_document(&document, Some((&other_source, &other_database)))
        .unwrap();
    assert_ne!(scene.images[&first_image].handle, handle);
    assert!(
        scene
            .runtime
            .world()
            .resource::<Assets<ImageAsset>>()
            .get(handle)
            .is_none()
    );
}

#[test]
fn prepared_material_reloads_use_shader_identity_and_keep_the_last_good_binding() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let image_id = asset_id(1);
    let material_id = asset_id(2);
    let shader_id = asset_id(3);
    let material = "assets/sprite.material.ron";
    let shader = "assets/sprite.wgsl";
    let shader_code = "fn material_fragment(sampled: vec4<f32>, tint: vec4<f32>, uv: vec2<f32>) -> vec4<f32> { return sampled * tint * material_parameters.color; }";
    write_image(root, "assets/sprite.png", image_id, PNG);
    fs::write(
        root.join(material),
        format!("SpriteMaterial(shader: \"{shader_id}\")"),
    )
    .unwrap();
    write_sidecar(root, material, material_id, "nara.material");
    fs::write(root.join(shader), shader_code).unwrap();
    write_sidecar(root, shader, shader_id, "nara.shader");

    let id = entity_id(1);
    let mut sprite = sprite_entity(id, 0, Some(image_id));
    let mut sprite_source = sprite.typed::<SpriteSource>().unwrap().unwrap();
    sprite_source.material = Some(material_id);
    sprite.set(&sprite_source).unwrap();
    let document = document(vec![sprite]);
    let source = DirAssetSource::new(root).unwrap();
    let empty = PreviewAssets::default();
    let original = PreviewAssets::load(&document, &source, &scan(root), &empty).unwrap();
    let mut scene = PreviewScene::new().unwrap();
    scene.install_document(&document, Some(&original)).unwrap();
    let entity = scene.entities[&id];
    let handle = scene.images[&image_id].handle;
    let binding = scene
        .runtime
        .world()
        .get::<Material2dBinding>(entity)
        .unwrap()
        .clone();

    fs::write(root.join(shader), "invalid WGSL").unwrap();
    let Err(error) = PreviewAssets::load(&document, &source, &scan(root), &original) else {
        panic!("invalid WGSL was accepted");
    };
    assert!(matches!(&error, ViewportError::Material(details) if details.path == shader));
    assert!(error.source().unwrap().is::<SpriteMaterialAssetError>());
    assert_eq!(
        scene.runtime.world().get::<Material2dBinding>(entity),
        Some(&binding)
    );
    assert_eq!(scene.images[&image_id].handle, handle);

    let moved = "assets/moved.wgsl";
    fs::rename(root.join(shader), root.join(moved)).unwrap();
    fs::rename(
        root.join(format!("{shader}.meta")),
        root.join(format!("{moved}.meta")),
    )
    .unwrap();
    fs::write(root.join(moved), shader_code).unwrap();
    let unchanged = PreviewAssets::load(&document, &source, &scan(root), &original).unwrap();
    assert!(original.same_content(&unchanged));

    fs::write(
        root.join(material),
        format!("SpriteMaterial(shader: \"{shader_id}\", color: (0.4,1.0,1.0,1.0))"),
    )
    .unwrap();
    fs::write(
        root.join(moved),
        shader_code.replace("sampled * tint", "sampled * tint * 0.8"),
    )
    .unwrap();
    fs::write(
        root.join("assets/sprite.png.meta"),
        format!("AssetMeta(id: \"{image_id}\", importer: \"nara.image\", settings: (srgb: false))"),
    )
    .unwrap();
    let updated = PreviewAssets::load(&document, &source, &scan(root), &unchanged).unwrap();
    assert!(!original.same_content(&updated));
    assert_ne!(original.image_hash(image_id), updated.image_hash(image_id));
    scene.install_document(&document, Some(&updated)).unwrap();
    let installed = scene
        .runtime
        .world()
        .get::<Material2dBinding>(entity)
        .unwrap();
    assert_ne!(
        installed.generation().shader().digest(),
        binding.generation().shader().digest()
    );
    assert_eq!(&installed.uniform_bytes()[..4], &0.4_f32.to_le_bytes());
    assert_eq!(scene.images[&image_id].handle, handle);
}

#[test]
fn an_unchanged_scene_tracks_a_moved_image_without_losing_the_last_good_preview() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let id = asset_id(1);
    let old_path = "assets/original.png";
    let new_path = "assets/sprites/moved.png";
    write_image(root, old_path, id, PNG);
    let mut document = document(vec![sprite_entity(entity_id(1), 0, Some(id))]);
    document.assets.insert(
        "sprite".into(),
        SceneAssetRecord {
            id,
            hint: VfsPath::new("original.png").unwrap(),
        },
    );
    let source = DirAssetSource::new(root).unwrap();
    let mut scene = PreviewScene::new().unwrap();
    scene
        .set_document(&document, Some((&source, &scan(root))))
        .unwrap();
    let handle = scene.images[&id].handle;
    let frame = scene.runtime.world().resource::<RealTime>().frame;

    fs::create_dir(root.join("assets/sprites")).unwrap();
    fs::rename(root.join(old_path), root.join(new_path)).unwrap();
    fs::rename(
        root.join(format!("{old_path}.meta")),
        root.join(format!("{new_path}.meta")),
    )
    .unwrap();
    let moved = scan(root);
    assert_eq!(
        moved.record_for_stable_id(id).unwrap().path().as_str(),
        new_path
    );
    fs::write(root.join(new_path), b"broken at its new location").unwrap();
    assert!(matches!(
        scene.set_document(&document, Some((&source, &moved))),
        Err(ViewportError::DecodeImage(details)) if details.path == new_path
    ));
    assert_eq!(scene.images[&id].handle, handle);
    let installed = scene.runtime.world().resource::<Assets<ImageAsset>>();
    assert_eq!(installed.get(handle).unwrap().pixels(), [128, 64, 32, 255]);

    fs::write(root.join(new_path), PNG).unwrap();
    scene
        .set_document(&document, Some((&source, &moved)))
        .unwrap();
    assert_eq!(scene.images[&id].handle, handle);
    assert_eq!(scene.runtime.world().resource::<RealTime>().frame, frame);

    write_sidecar(root, new_path, id, "nara.raw");
    let wrong_kind = scan(root);
    assert!(matches!(
        scene.set_document(&document, Some((&source, &wrong_kind))),
        Err(ViewportError::InvalidImageAssetKind { id: actual, path, .. })
            if actual == id && path == new_path
    ));
    assert_eq!(scene.images[&id].handle, handle);
    assert_eq!(scene.runtime.world().resource::<RealTime>().frame, frame);
}

#[test]
fn extracted_camera_matches_logical_picking_after_dpi_rounding() {
    let camera = ViewportCamera2D::new(
        PanelSize::new(501.25, 263.75).unwrap(),
        WorldPoint(Vec2::new(7.0, -23.0)),
        1.7,
    )
    .unwrap();
    let mut scene = PreviewScene::new().unwrap();
    for scale in [1.0, 1.25, 1.5, 2.0] {
        let extent = crate::viewport::physical_extent(&camera, scale).unwrap();
        let input = scene.render_input(camera, extent).unwrap();
        let view = &input.packet().views()[0];
        let physical = Vec2::new(extent.width as f32, extent.height as f32);
        for point in [Vec2::ZERO, Vec2::new(45.0, 29.0), Vec2::new(-80.0, -52.0)] {
            let expected = camera.world_to_panel(WorldPoint(point)).unwrap().0;
            let viewport = view.world_to_viewport(point).unwrap();
            let actual = viewport / physical * camera.panel_size().as_vec2();
            assert!(
                (expected - actual).length() < 0.0002,
                "{scale}: {expected} != {actual}"
            );
            assert!((view.viewport_to_world(viewport).unwrap() - point).length() < 0.0002);
        }
    }
}

#[test]
fn incremental_preview_only_reads_delta_rows_and_preserves_surviving_children() {
    let [parent, child, other, new] = [1, 2, 3, 4].map(entity_id);
    let spatial = |id, position| {
        let mut row = SceneEntity::new(id, "Spatial");
        row.set(&Transform3d {
            translation: position,
            ..Transform3d::IDENTITY
        })
        .unwrap();
        row
    };
    let mut nested = spatial(child, Vec3::Y);
    nested.parent = Some(parent);
    let mut doc = document(vec![
        spatial(parent, Vec3::X),
        nested,
        spatial(other, Vec3::Z),
    ]);
    let mut scene = PreviewScene::new().unwrap();
    let assets = PreviewAssets::default();
    scene.install_document(&doc, Some(&assets)).unwrap();
    let child_entity = scene.entities[&child];
    let position = |scene: &PreviewScene, id| Vec3::from(scene.world_3d(id).unwrap().translation);
    assert_eq!(position(&scene, child), Vec3::X + Vec3::Y);
    // A sentinel change outside the delta must not be decoded or applied.
    doc.entities[2] = spatial(other, Vec3::Z * 10.);
    doc.entities[0] = spatial(parent, Vec3::X * 2.);
    scene
        .install_changes(
            &doc,
            &assets,
            &SceneChangeSet {
                updated: vec![parent],
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(position(&scene, child), Vec3::X * 2. + Vec3::Y);
    assert_eq!(position(&scene, other), Vec3::Z);
    doc.entities.remove(0);
    doc.entities[0].parent = Some(new);
    doc.entities.push(spatial(new, Vec3::NEG_X));
    scene
        .install_changes(
            &doc,
            &assets,
            &SceneChangeSet {
                added: vec![new],
                updated: vec![child],
                removed: vec![parent],
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(scene.entities[&child], child_entity);
    assert_eq!(position(&scene, child), Vec3::NEG_X + Vec3::Y);
    assert!(scene.world_3d(parent).is_none());
    assert_eq!(scene.visible_3d().count(), 3);
    let frame = scene.runtime.world().resource::<RealTime>().frame;
    scene
        .install_changes(&doc, &assets, &SceneChangeSet::default())
        .unwrap();
    assert_eq!(scene.runtime.world().resource::<RealTime>().frame, frame);
    scene
        .install_changes(
            &doc,
            &assets,
            &SceneChangeSet {
                structural_reset: true,
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(position(&scene, other), Vec3::Z * 10.);
}

#[test]
fn authored_complex_collider_bounds_include_offsets_and_scaled_heights() {
    let bounds = |source: Collider3dSource| {
        let mut row = SceneEntity::new(entity_id(1), "geometry");
        row.set(&source).unwrap();
        SceneRow::read(&row).unwrap().bounds.unwrap().bounds
    };
    for shape in ["trimesh", "convex_hull"] {
        let mut c = Collider3dSource {
            shape: shape.into(),
            vertices: vec![
                Vec3::new(4., 2., 3.),
                Vec3::new(6., 2., 3.),
                Vec3::new(4., 5., 3.),
                Vec3::new(4., 2., 7.),
            ],
            ..Default::default()
        };
        c.indices.0 = vec![0, 1, 2, 0, 2, 3];
        let b = bounds(c);
        assert_eq!(b.min(), Vec3::new(4., 2., 3.));
        assert_eq!(b.max(), Vec3::new(6., 5., 7.));
    }
    let mut c = Collider3dSource {
        shape: "heightfield".into(),
        heightfield_rows: 2,
        heightfield_columns: 2,
        heightfield_scale: Vec3::new(4., 3., 6.),
        ..Default::default()
    };
    c.heights.0 = vec![2., 3., -1., 4.];
    let b = bounds(c);
    assert_eq!(b.min(), Vec3::new(-2., -3., -3.));
    assert_eq!(b.max(), Vec3::new(2., 12., 3.));
}

#[test]
fn spatial_only_components_select_3d_mode() {
    use nara_reflect::{ComponentSchemaVersion, ComponentTypeId, ComponentValue};
    for component in [
        "nara.RigidBody3d",
        "nara.Billboard3dSource",
        "nara.WorldUi3d",
        "nara.Light3d",
        "nara.SpotLight",
        "nara.Decal3dSource",
        "nara.PointLight2d",
        "nara.SpriteSource",
    ] {
        let mut row = SceneEntity::new(entity_id(1), "marker");
        row.components.insert(
            ComponentTypeId::new(component),
            nara_scene::authoring::SceneComponent::known(
                ComponentSchemaVersion::ONE,
                ComponentValue::Bool(true),
            ),
        );
        assert_eq!(
            is_3d(&row),
            !matches!(component, "nara.PointLight2d" | "nara.SpriteSource")
        );
    }
}

#[test]
fn bare_camera_retains_pick_bounds_without_a_clay_mesh() {
    let id = entity_id(1);
    let mut camera = SceneEntity::new(id, "Camera");
    camera.set(&Camera3dSource::default()).unwrap();
    let mut scene = PreviewScene::new().unwrap();
    scene
        .install_document(&document(vec![camera]), None)
        .unwrap();
    let marker = scene.marker(id).unwrap();
    assert!(marker.camera && marker.empty);
    assert!(
        scene
            .world()
            .get::<nara_render_3d::Mesh3d>(scene.entities[&id])
            .is_none()
    );
    assert!(
        nara_editor_core::viewport3d::PickCandidate3D::new(
            id,
            marker.bounds,
            scene.world_3d(id).unwrap()
        )
        .is_some()
    );
}

#[test]
fn incremental_lights_replace_studio_and_proxy_geometry_survives_transform_edits() {
    use nara_render_3d::{Mesh3d, ProceduralSky, StandardMaterial};
    let [shape, lamp] = [1, 2].map(entity_id);
    let mut object = SceneEntity::new(shape, "Capsule");
    object
        .set(&Collider3dSource {
            shape: "capsule_y".into(),
            half_height: 0.8,
            radius: 0.4,
            ..Default::default()
        })
        .unwrap();
    let mut doc = document(vec![object]);
    let assets = PreviewAssets::default();
    let mut scene = PreviewScene::new().unwrap();
    scene.install_document(&doc, Some(&assets)).unwrap();
    let camera = scene.shaded.camera;
    let entity = scene.entities[&shape];
    let mesh = scene.world().get::<Mesh3d>(entity).unwrap().clone();
    assert!(scene.world().get::<StandardMaterial>(entity).is_some());
    assert!(scene.world().get::<ProceduralSky>(camera).is_some());
    let mut light = SceneEntity::new(lamp, "Lamp");
    light.set(&PointLight::default()).unwrap();
    doc.entities.push(light);
    doc.entities[0]
        .set(&Transform3d::from_translation(Vec3::X))
        .unwrap();
    scene
        .install_changes(
            &doc,
            &assets,
            &SceneChangeSet {
                added: vec![lamp],
                updated: vec![shape],
                ..Default::default()
            },
        )
        .unwrap();
    let lamp_entity = scene.entities[&lamp];
    assert_eq!(scene.world().get::<Mesh3d>(entity), Some(&mesh));
    assert!(scene.world().get::<Mesh3d>(lamp_entity).is_none());
    assert!(scene.world().get::<ProceduralSky>(camera).is_none());
    let edited = PointLight {
        intensity: 5.,
        ..Default::default()
    };
    doc.entities[1].set(&edited).unwrap();
    scene
        .install_changes(
            &doc,
            &assets,
            &SceneChangeSet {
                updated: vec![lamp],
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(scene.world().get::<PointLight>(lamp_entity), Some(&edited));
    doc.entities.pop();
    scene
        .install_changes(
            &doc,
            &assets,
            &SceneChangeSet {
                removed: vec![lamp],
                ..Default::default()
            },
        )
        .unwrap();
    assert!(scene.world().get::<ProceduralSky>(camera).is_some());
}

#[test]
fn model_reload_preserves_instances_and_reports_invalid_sources_without_losing_the_scene() {
    use nara_asset::model::export_mesh_to_glb;
    use nara_render_3d::{Mesh3d, Outline3d};
    use nara_scene::spatial::Children;
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    fs::create_dir(root.join("assets")).unwrap();
    let path = "assets/fixture.glb";
    let model = AssetProductRef::primary(asset_id(1));
    let write = |size| {
        let mesh = nara_render_data::geometry::cuboid(size).unwrap();
        fs::write(
            root.join(path),
            export_mesh_to_glb(&mesh, &Default::default()).unwrap(),
        )
        .unwrap();
    };
    write(Vec3::splat(2.));
    write_sidecar(root, path, model.source_id(), nara_asset::MODEL_IMPORTER);
    let source = DirAssetSource::new(root).unwrap();
    let database = scan(root);
    let id = entity_id(1);
    let mut row = SceneEntity::new(id, "Model");
    row.set(&ModelScene3dSource {
        model,
        material: None,
        enable_cameras: false,
        enable_shadows: false,
        animation_root: None,
        collider: "none".into(),
    })
    .unwrap();
    let mut doc = document(vec![row, sprite_entity(entity_id(2), 0, None)]);
    let mut scene = PreviewScene::new().unwrap();
    let assets = PreviewAssets::load(&doc, &source, &database, &PreviewAssets::default()).unwrap();
    assert!(assets.errors.is_empty(), "{:?}", assets.errors);
    scene.install_document(&doc, Some(&assets)).unwrap();
    let root_entity = scene.entities[&id];
    let mut children = vec![root_entity];
    let primitive = loop {
        let child = children.pop().unwrap();
        if scene.world().get::<Mesh3d>(child).is_some() {
            break child;
        }
        children.extend(
            scene
                .world()
                .get::<Children>(child)
                .unwrap()
                .iter()
                .copied(),
        );
    };
    let camera = ViewportCamera3D::new(
        PanelSize::new(800., 520.).unwrap(),
        Vec3::Z * 8.,
        Vec3::ZERO,
        Default::default(),
    )
    .unwrap();
    let extent = Extent2d::new(800, 520).unwrap();
    scene
        .render_input_3d(camera, extent, CameraShading3d::Lit, &[id])
        .unwrap();
    doc.entities[0]
        .set(&Transform3d::from_translation(Vec3::X))
        .unwrap();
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
    assert!(scene.world().get::<Outline3d>(primitive).is_some());
    assert_eq!(
        scene
            .world()
            .get::<GlobalTransform3d>(primitive)
            .unwrap()
            .affine()
            .translation
            .x,
        1.
    );
    scene
        .render_input_3d(camera, extent, CameraShading3d::Lit, &[])
        .unwrap();
    assert!(scene.world().get::<Outline3d>(primitive).is_none());
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        let lock = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(root.join(path))
            .unwrap();
        let blocked = PreviewAssets::load(&doc, &source, &database, &assets).unwrap();
        assert!(blocked.needs_retry(), "{:?}", blocked.errors);
        assert!(std::sync::Arc::ptr_eq(
            &blocked.models[&model],
            &assets.models[&model]
        ));
        drop(lock);
        let restored = PreviewAssets::load(&doc, &source, &database, &blocked).unwrap();
        assert!(restored.same_content(&assets));
    }
    fs::write(root.join(path), b"invalid").unwrap();
    let invalid = PreviewAssets::load(&doc, &source, &database, &assets).unwrap();
    assert!(matches!(
        invalid.diagnostics().next(),
        Some(ViewportError::Model { .. })
    ));
    assert!(!invalid.needs_retry());
    scene.install_document(&doc, Some(&invalid)).unwrap();
    assert!(scene.world().get::<Mesh3d>(primitive).is_some());
    assert!(scene.selection_quad(entity_id(2)).is_some());
    write(Vec3::splat(3.));
    let replacement = PreviewAssets::load(&doc, &source, &database, &invalid).unwrap();
    scene.install_document(&doc, Some(&replacement)).unwrap();
    assert!(scene.world().get_entity(primitive).is_err());
    assert!(
        scene
            .marker(id)
            .unwrap()
            .bounds
            .size()
            .abs_diff_eq(Vec3::splat(3.), 1e-4)
    );
}

#[test]
fn failed_proxy_install_preserves_previous_world_and_assets() {
    use nara_asset::{AssetEvents, AssetStates};
    use nara_render_3d::Mesh3d;
    let dir = tempfile::tempdir().unwrap();
    let image = asset_id(1);
    write_image(dir.path(), "assets/sprite.png", image, PNG);
    let source = DirAssetSource::new(dir.path()).unwrap();
    let first = entity_id(1);
    let second = entity_id(2);
    let mut original = document(vec![sprite_entity(first, 0, Some(image))]);
    let mut scene = PreviewScene::new().unwrap();
    scene
        .set_document(&original, Some((&source, &scan(dir.path()))))
        .unwrap();
    let handle = scene.images[&image].handle;
    let events = scene.world().resource::<AssetEvents>().sequence();
    let version = scene.world().resource::<AssetStates>().version(handle.id());
    let mut row = SceneEntity::new(second, "Proxy");
    // A finite, positive half extent whose full size cannot be represented.
    row.set(&Collider3dSource {
        half_extents: Vec3::splat(f32::MAX),
        ..Default::default()
    })
    .unwrap();
    let invalid = document(vec![row]);
    let assets = scene.source_assets.clone();
    let changes = SceneChangeSet {
        removed: vec![first],
        added: vec![second],
        ..Default::default()
    };
    for incremental in [false, true] {
        let result = if incremental {
            scene.install_changes(&invalid, &assets, &changes)
        } else {
            scene.install_document(&invalid, Some(&assets))
        };
        assert!(
            matches!(result, Err(ViewportError::Geometry(_))),
            "{result:?}"
        );
        assert_eq!(scene.document.as_ref(), Some(&original));
        assert!(!scene.entities.contains_key(&second));
        assert!(scene.selection_quad(first).is_some());
        assert!(
            scene
                .world()
                .resource::<Assets<ImageAsset>>()
                .contains(handle)
        );
        assert_eq!(
            scene.world().resource::<AssetStates>().version(handle.id()),
            version
        );
        assert_eq!(scene.world().resource::<AssetEvents>().sequence(), events);
    }
    for shape in ["mesh_bounds", "mesh_trimesh", "convex_hull_set"] {
        original.entities[0]
            .set(&Collider3dSource {
                shape: shape.into(),
                half_extents: Vec3::ZERO,
                mesh: Some(AssetProductRef::primary(asset_id(2))),
                ..Default::default()
            })
            .unwrap();
        scene.install_document(&original, Some(&assets)).unwrap();
        assert_eq!(scene.marker(first).unwrap().bounds.size(), Vec3::ONE);
        assert!(
            scene
                .world()
                .get::<Mesh3d>(scene.entities[&first])
                .is_some()
        );
    }
}

#[test]
fn hidden_parent_light_restores_studio_lighting() {
    use nara_render_3d::{ProceduralSky, Skybox};
    let mut parent = SceneEntity::new(entity_id(1), "Rig");
    parent.set(&Transform3d::IDENTITY).unwrap();
    let mut light = SceneEntity::new(entity_id(2), "Key");
    light.parent = Some(parent.id);
    light.set(&DirectionalLight::default()).unwrap();
    let mut doc = document(vec![parent, light]);
    let mut scene = PreviewScene::new().unwrap();
    let assets = PreviewAssets::default();
    scene.install_document(&doc, Some(&assets)).unwrap();
    let camera = scene.shaded.camera;
    let changes = SceneChangeSet {
        updated: vec![entity_id(1)],
        ..Default::default()
    };
    for hidden in [true, false, true] {
        doc.entities[0]
            .set(&if hidden {
                Visibility::Hidden
            } else {
                Visibility::Inherited
            })
            .unwrap();
        scene.install_changes(&doc, &assets, &changes).unwrap();
        assert_eq!(scene.world().get::<ProceduralSky>(camera).is_some(), hidden);
        assert_eq!(scene.visible_pose(entity_id(2)).is_none(), hidden);
    }
    doc.entities[1].set(&SkyboxSource::default()).unwrap();
    let mut sky = SceneEntity::new(entity_id(3), "Visible sky");
    sky.set(&SkyboxSource {
        color: Color::WHITE,
        ..Default::default()
    })
    .unwrap();
    doc.entities.push(sky);
    scene.install_document(&doc, Some(&assets)).unwrap();
    assert_eq!(
        scene.world().get::<Skybox>(camera).unwrap().color,
        Color::WHITE
    );
}

fn model_entity(
    id: EntityUuid,
    model: AssetProductRef,
    material: Option<AssetProductRef>,
) -> SceneEntity {
    let mut row = SceneEntity::new(id, "Model");
    row.set(&ModelScene3dSource {
        model,
        material,
        enable_cameras: false,
        enable_shadows: false,
        animation_root: None,
        collider: "none".into(),
    })
    .unwrap();
    row
}

#[test]
fn external_material_and_texture_overrides_follow_reload_and_retirement() {
    use nara_asset::{
        AssetServer, AssetStates,
        model::{Material3dAsset, export_mesh_to_glb},
    };
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let model = AssetProductRef::primary(asset_id(1));
    let material = AssetProductRef::primary(asset_id(2));
    let image = AssetProductRef::primary(asset_id(3));
    write_image(root, "assets/image.png", asset_id(3), PNG);
    let glb = export_mesh_to_glb(
        &nara_render_data::geometry::cuboid(Vec3::ONE).unwrap(),
        &Default::default(),
    )
    .unwrap();
    fs::write(root.join("assets/model.glb"), glb).unwrap();
    write_sidecar(
        root,
        "assets/model.glb",
        asset_id(1),
        nara_asset::MODEL_IMPORTER,
    );
    let write = |roughness: f32| {
        let text = format!(
            r#"(
            roughness: {roughness},
            base_color_texture: Some((texture: (source: "{}", product: (kind: "primary")))),
        )"#,
            asset_id(3)
        );
        fs::write(root.join("assets/paint.mat3d.ron"), text).unwrap()
    };
    write(0.42);
    write_sidecar(
        root,
        "assets/paint.mat3d.ron",
        asset_id(2),
        nara_asset::MATERIAL_3D_IMPORTER,
    );
    let source = DirAssetSource::new(root).unwrap();
    let mut doc = document(vec![
        model_entity(entity_id(1), model, Some(material)),
        model_entity(entity_id(2), model, Some(material)),
    ]);
    let mut scene = PreviewScene::new().unwrap();
    let load = |doc: &SceneDocument, prev: &PreviewAssets| {
        PreviewAssets::load(doc, &source, &scan(root), prev).unwrap()
    };
    let first = load(&doc, &PreviewAssets::default());
    assert!(first.errors.is_empty(), "{:?}", first.errors);
    assert!(first.same_content(&load(&doc, &first)));
    // A conflict on the last product type must not publish the earlier images or
    // materials, reserve their catalogue entries or spawn any model nodes.
    let mut conflict = PreviewScene::new().unwrap();
    let mesh = *first.models[&model].meshes.keys().next().unwrap();
    conflict
        .runtime
        .with_driver_scope(|scope| {
            scope.with_world_mut(|world| {
                world
                    .resource_mut::<AssetServer>()
                    .reserve_product::<ImageAsset>(mesh)
                    .unwrap();
            })
        })
        .unwrap();
    let before = conflict.world().resource::<AssetServer>().clone();
    assert!(matches!(
        conflict.install_document(&doc, Some(&first)),
        Err(ViewportError::Asset(_))
    ));
    assert_eq!(&before, conflict.world().resource::<AssetServer>());
    assert!(conflict.entities.is_empty());
    assert!(conflict.world().resource::<Assets<ImageAsset>>().is_empty());
    scene.install_document(&doc, Some(&first)).unwrap();
    let server = scene.world().resource::<AssetServer>();
    let mh = server
        .get_product_handle::<Material3dAsset>(material)
        .unwrap();
    let ih = server.get_product_handle::<ImageAsset>(image).unwrap();
    let version = scene.world().resource::<AssetStates>().version(ih.id());
    let hash = scene
        .world()
        .resource::<Assets<ImageAsset>>()
        .get(ih)
        .unwrap()
        .content_hash();
    write(0.9);
    let next = load(&doc, &first);
    assert!(!first.same_content(&next));
    scene.install_document(&doc, Some(&next)).unwrap();
    assert_eq!(
        scene
            .world()
            .resource::<Assets<Material3dAsset>>()
            .get(mh)
            .unwrap()
            .descriptor()
            .roughness,
        0.9
    );
    assert_eq!(
        scene.world().resource::<AssetStates>().version(ih.id()),
        version
    );
    fs::write(
        root.join("assets/image.png.meta"),
        format!(
            r#"AssetMeta(id:"{}",importer:"nara.image",settings:(srgb:false))"#,
            asset_id(3)
        ),
    )
    .unwrap();
    let updated = load(&doc, &next);
    assert!(!next.same_content(&updated));
    scene.install_document(&doc, Some(&updated)).unwrap();
    assert_ne!(
        scene
            .world()
            .resource::<Assets<ImageAsset>>()
            .get(ih)
            .unwrap()
            .content_hash(),
        hash
    );
    doc.entities.pop();
    let single = load(&doc, &updated);
    scene.install_document(&doc, Some(&single)).unwrap();
    assert!(scene.world().resource::<Assets<ImageAsset>>().contains(ih));
    assert!(
        scene
            .world()
            .resource::<Assets<Material3dAsset>>()
            .contains(mh)
    );
    fs::write(root.join("assets/paint.mat3d.ron"), "invalid").unwrap();
    let invalid = load(&doc, &single);
    assert!(invalid.errors.contains_key(&material));
    assert!(invalid.surfaces.images.contains_key(&image));
    write(0.9);
    doc.entities[0] = model_entity(entity_id(1), model, None);
    let meta = format!(
        r#"AssetMeta(id:"{}", importer:"nara.baozi", settings:(
        material_overrides:{{"material:name:Material":(source:"{}", product:(kind:"primary"))}}
    ))"#,
        asset_id(1),
        asset_id(2)
    );
    fs::write(root.join("assets/model.glb.meta"), meta).unwrap();
    let remapped = load(&doc, &single);
    assert!(remapped.errors.is_empty(), "{:?}", remapped.errors);
    assert!(remapped.surfaces.materials.contains_key(&material));
    scene.install_document(&doc, Some(&remapped)).unwrap();
    // A linked product can also come from a second model which is not instantiated.
    let external = nara_asset::model::named_material_product(asset_id(5), "Material").unwrap();
    let textured = export_mesh_to_glb(
        &nara_render_data::geometry::cuboid(Vec3::ONE).unwrap(),
        &nara_asset::model::GlbExportMaterial {
            base_color_texture: Some(nara_asset::model::GlbExportTexture::Rgba8 {
                width: 1,
                height: 1,
                pixels: &[12, 160, 96, 255],
            }),
            ..Default::default()
        },
    )
    .unwrap();
    fs::write(root.join("assets/external.glb"), textured).unwrap();
    write_sidecar(
        root,
        "assets/external.glb",
        asset_id(5),
        nara_asset::MODEL_IMPORTER,
    );
    doc.entities[0] = model_entity(entity_id(1), model, Some(external));
    let linked = load(&doc, &remapped);
    assert!(linked.errors.is_empty(), "{:?}", linked.errors);
    let texture = linked.surfaces.materials[&external]
        .dependencies()
        .next()
        .unwrap()
        .0;
    assert!(linked.surfaces.images.contains_key(&texture));
    scene.install_document(&doc, Some(&linked)).unwrap();
    let texture_handle = scene
        .world()
        .resource::<AssetServer>()
        .get_product_handle::<ImageAsset>(texture)
        .unwrap();
    assert!(
        scene
            .world()
            .resource::<Assets<ImageAsset>>()
            .contains(texture_handle)
    );
    doc.entities.clear();
    let empty = load(&doc, &linked);
    scene.install_document(&doc, Some(&empty)).unwrap();
    assert!(
        !scene
            .world()
            .resource::<Assets<ImageAsset>>()
            .contains(texture_handle)
    );
    assert!(!scene.world().resource::<Assets<ImageAsset>>().contains(ih));
    assert!(
        !scene
            .world()
            .resource::<Assets<Material3dAsset>>()
            .contains(mh)
    );
}

#[test]
fn morph_and_skinned_model_bounds_match_presented_geometry() {
    use nara_render_3d::{Mesh3d, SkinnedMesh};
    use nara_scene::spatial::{Children, MorphWeights3d};
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir(root.join("assets")).unwrap();
    let path = "assets/posed.glb";
    let mut bin = Vec::new();
    bin.extend(
        [0_f32, 0., 0., 1., 0., 0., 0., 1., 0.]
            .into_iter()
            .flat_map(f32::to_le_bytes),
    );
    bin.extend([0_u8; 12]);
    bin.extend(
        [1_f32, 0., 0., 0.]
            .repeat(3)
            .into_iter()
            .flat_map(f32::to_le_bytes),
    );
    bin.extend(
        [0_f32, 4., 0.]
            .repeat(3)
            .into_iter()
            .flat_map(f32::to_le_bytes),
    );
    let json = r#"{
        "asset":{"version":"2.0"},"scene":0,"scenes":[{"nodes":[0,1,2]}],
        "nodes":[{"mesh":0,"skin":0,"weights":[0.75],"translation":[2,0,0]},
                 {"translation":[5,0,0]}, {"mesh":0}],
        "skins":[{"joints":[1]}], "buffers":[{"byteLength":132}],
        "bufferViews":[{"buffer":0,"byteLength":36},
            {"buffer":0,"byteOffset":36,"byteLength":12,"byteStride":4},
            {"buffer":0,"byteOffset":48,"byteLength":48},
            {"buffer":0,"byteOffset":96,"byteLength":36}],
        "accessors":[{"bufferView":0,"componentType":5126,"count":3,"type":"VEC3","min":[0,0,0],"max":[1,1,0]},
            {"bufferView":1,"componentType":5121,"count":3,"type":"VEC4"},
            {"bufferView":2,"componentType":5126,"count":3,"type":"VEC4"},
            {"bufferView":3,"componentType":5126,"count":3,"type":"VEC3","min":[0,4,0],"max":[0,4,0]}],
        "meshes":[{"weights":[0.25],"primitives":[{"attributes":{"POSITION":0,"JOINTS_0":1,"WEIGHTS_0":2},"targets":[{"POSITION":3}]}]}]
    }"#;
    let mut json = json.as_bytes().to_vec();
    json.resize(json.len().next_multiple_of(4), b' ');
    let mut bytes = b"glTF".to_vec();
    bytes.extend(2_u32.to_le_bytes());
    bytes.extend(((28 + json.len() + bin.len()) as u32).to_le_bytes());
    for (tag, data) in [(b"JSON", json), (b"BIN\0", bin)] {
        bytes.extend((data.len() as u32).to_le_bytes());
        bytes.extend(tag);
        bytes.extend(data);
    }
    fs::write(root.join(path), bytes).unwrap();
    write_sidecar(root, path, asset_id(1), nara_asset::MODEL_IMPORTER);
    let id = entity_id(1);
    let doc = document(vec![model_entity(
        id,
        AssetProductRef::primary(asset_id(1)),
        None,
    )]);
    let mut scene = PreviewScene::new().unwrap();
    scene
        .set_document(
            &doc,
            Some((&DirAssetSource::new(root).unwrap(), &scan(root))),
        )
        .unwrap();
    assert!(
        scene.source_assets.errors.is_empty(),
        "{:?}",
        scene.source_assets.errors
    );
    let world = scene.world();
    let mut children = vec![scene.entities[&id]];
    let mut positions = Vec::new();
    while let Some(entity) = children.pop() {
        if let Some(list) = world.get::<Children>(entity) {
            children.extend(list.iter().copied());
        }
        let Some(slot) = world.get::<Mesh3d>(entity) else {
            continue;
        };
        let mesh = nara_asset::AssetResolver::resolve(world, Some(&slot.0))
            .value
            .unwrap();
        let global = world.get::<GlobalTransform3d>(entity).unwrap().affine();
        let weight = world.get::<MorphWeights3d>(entity).unwrap().weights[0];
        let skin = world.get::<SkinnedMesh>(entity);
        assert_eq!(weight, if skin.is_some() { 0.75 } else { 0.25 });
        for &p in mesh.positions() {
            let morphed = p + Vec3::Y * (4. * weight);
            let posed = skin.map_or(morphed, |s| s.joint_matrices()[0].transform_point3(morphed));
            positions.push(global.transform_point3(posed));
        }
    }
    assert_eq!(positions.len(), 6);
    let bounds = scene.marker(id).unwrap().bounds;
    assert_eq!(bounds, Aabb3d::from_points(positions).unwrap());
    // The importer maps the glTF fixture into the engine basis.
    assert_eq!(bounds.min(), Vec3::new(-6., 1., 0.));
    assert_eq!(bounds.max(), Vec3::new(0., 4., 0.));
}

#[test]
fn configured_obj_scope_matches_cook_texture_override_slots() {
    use nara_asset::AssetPathScope;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let prefix = AssetSourcePath::new("content/art").unwrap();
    let model = AssetProductRef::primary(asset_id(1));
    let image = AssetProductRef::primary(asset_id(4));
    write_image(root, "content/art/models/tile.png", asset_id(3), PNG);
    write_image(root, "content/art/override.png", asset_id(4), PNG);
    fs::write(
        root.join("content/art/models/paint.mtl"),
        "newmtl paint\nKd 1 1 1\nmap_Kd tile.png\n",
    )
    .unwrap();
    write_sidecar(
        root,
        "content/art/models/paint.mtl",
        asset_id(2),
        "nara.raw",
    );
    fs::write(root.join("content/art/models/mesh.obj"), "mtllib paint.mtl\nusemtl paint\nv 0 0 0\nv 1 0 0\nv 0 1 0\nvt 0 0\nvt 1 0\nvt 0 1\nf 1/1 2/2 3/3\n").unwrap();
    fs::write(
        root.join("content/art/models/mesh.obj.meta"),
        format!(
            r#"AssetMeta(
        id:"{}", importer:"nara.baozi", settings:(texture_overrides:{{
            "image:srgb:obj:models/tile.png":(source:"{}",product:(kind:"primary"))
        }}))"#,
            asset_id(1),
            asset_id(4)
        ),
    )
    .unwrap();
    let source = DirAssetSource::new(root).unwrap();
    let db =
        ProjectAssetDatabase::scan(root, std::slice::from_ref(&prefix), AssetScanMode::ReadOnly)
            .unwrap();
    let doc = document(vec![model_entity(entity_id(1), model, None)]);
    let assets = PreviewAssets::load_scoped(
        &doc,
        &source,
        &db,
        AssetPathScope::under(prefix),
        &PreviewAssets::default(),
    )
    .unwrap();
    assert!(assets.errors.is_empty(), "{:?}", assets.errors);
    assert!(
        assets.surfaces.images.contains_key(&image),
        "{:?}",
        assets.surfaces.images.keys()
    );
    assert_eq!(assets.surfaces.images.len(), 1);
}
