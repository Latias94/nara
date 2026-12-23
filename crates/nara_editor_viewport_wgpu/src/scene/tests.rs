use std::{error::Error as _, fs};

use nara_asset::{AssetScanMode, AssetSourcePath, image::ImageImportError};
use nara_core::Quat;
use nara_core::vfs::VfsPath;
use nara_editor_viewport::viewport::{PanelPoint, PanelSize, WorldPoint};
use nara_render_2d::material::Material2dAssetError;
use nara_render_data::{
    LightOccluder2d, LightOccluderShape2d, LightShadow2d, Lighting2d, PointLight2d, SpotLight2d,
    Unlit2d,
};
use nara_scene::authoring::SceneAssetRecord;

use super::*;

mod lighting_tier1;
mod unified_spatial;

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
    let [root, local, authored] = [1, 2, 3].map(entity_id);
    let mut child = SceneEntity::new(authored, "Child");
    child.parent = Some(local);
    child.set(&Transform::IDENTITY).unwrap();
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
    let clip = PropertyAnimationClip::from_ron(&format!(
        r#"(duration_ns: 1000000000, mode: Loop, tracks: [(
            target_child: Some("{authored}"), component: "nara.Transform", path: "rotation_z",
            keyframes: [(time_ns: 0, value: F32(0.0)), (time_ns: 1000000000, value: F32(1.0))],
        )])"#
    ))
    .unwrap();
    let stamp = PreviewStamp {
        document: session.stamp(),
        assets: crate::AssetRevision::default(),
    };
    let rotation = |s: &PreviewScene| {
        s.runtime
            .world()
            .get::<Transform>(s.entities[&resolved])
            .unwrap()
            .rotation
    };
    scene
        .preview_animation(doc, stamp, Some((root, &clip, clip.duration())))
        .unwrap();
    assert!(rotation(&scene).abs_diff_eq(Quat::from_rotation_z(1.0), 1e-6));
    scene.preview_animation(doc, stamp, None).unwrap();
    assert_eq!(rotation(&scene), Quat::IDENTITY);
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
    sprite.set(&Transform::from_xy(12_000.0, -8_000.0)).unwrap();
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
    let parent_transform = Transform::from_xyz(3.0, 2.0, -8.0)
        .with_rotation_z(0.3)
        .with_scale(Vec3::new(2.0, 1.0, 3.0));
    parent.set(&parent_transform).unwrap();
    parent
        .set(&RenderOrder2d {
            sub_order: 4.0,
            ..Default::default()
        })
        .unwrap();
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
    back.set(&Transform::from_xyz(0.0, 0.0, 12.0)).unwrap();
    back.set(&RenderOrder2d {
        sub_order: 1.0,
        ..Default::default()
    })
    .unwrap();
    let mut hidden = sprite_entity(hidden_id, 10, None);
    hidden.parent = Some(parent_id);
    hidden.set(&ColliderSource::default()).unwrap();
    let mut document = document(vec![front, parent, back, hidden]);
    let mut scene = PreviewScene::new().unwrap();
    scene.set_document(&document, None).unwrap();
    let projected = Affine2::from_scale_angle_translation(
        parent_transform.scale.truncate(),
        0.3,
        parent_transform.xy(),
    );
    for id in [parent_id, front_id] {
        assert!(scene.world_affine(id).unwrap().abs_diff_eq(projected, 1e-6));
    }
    assert_eq!(scene.selection_quad(hidden_id), None);

    let mut overlay = OverlayFrame::default();
    let stroke = OverlayStroke::new(Color::WHITE, 1.0);
    scene.append_colliders(&mut overlay, stroke);
    // Authoritative `resolve_authored_collider` bakes only the entity's local scale,
    // matching `nara_physics2d` runtime hydration and `nara_project` spatial inspection.
    assert!(
        matches!(overlay.primitives.as_slice(), [OverlayPrimitive::Circle { center, radius, .. }]
            if *center == parent_transform.xy() && (*radius - 2.0).abs() < 1e-6)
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
        .set(&Transform::from_xy(4.0, 7.0))
        .unwrap();
    document.entities[1] = sprite_entity(second_id, 0, Some(missing_image));
    assert!(matches!(
        scene.set_document(&document, assets),
        Err(PreviewError::MissingImageAsset { id }) if id == missing_image
    ));
    document.entities[1] = sprite_entity(second_id, 0, Some(other_image));
    let error = scene.set_document(&document, assets).unwrap_err();
    assert!(
        matches!(&error, PreviewError::DecodeImage(details) if details.path == "assets/invalid.png")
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
        Err(PreviewError::SourceTooLarge { path, limit: IMAGE_LIMIT }) if path == "assets/invalid.png"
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
fn material_only_image_and_project_shader_refresh_in_the_preview() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let [texture, material, shader, module] = [1, 2, 3, 4].map(asset_id);
    write_image(root, "assets/mask.png", texture, PNG);
    let path = "assets/mask.mat2d.ron";
    fs::write(
        root.join(path),
        format!(r#"Material2d(shader: "{shader}", textures: {{"mask": "{texture}"}})"#),
    )
    .unwrap();
    write_sidecar(root, path, material, nara_asset::MATERIAL_2D_IMPORTER);
    fs::write(
        root.join("assets/tuning.wesl"),
        "fn gain() -> f32 { return 0.25; }",
    )
    .unwrap();
    write_sidecar(
        root,
        "assets/tuning.wesl",
        module,
        nara_asset::SHADER_LIB_IMPORTER,
    );
    fs::write(
        root.join("assets/mask.2d.wesl"),
        r#"import package::tuning::gain;
        @if(BOOST) fn factor() -> f32 { return gain(); }
        @else fn factor() -> f32 { return 1.0; }
        fn material_fragment(sampled: vec4f, tint: vec4f, uv: vec2f) -> vec4f {
            return sampled * tint * textureSample(mask, sprite_sampler, uv) * factor();
        }"#,
    )
    .unwrap();
    let toggle = |enabled: bool| {
        fs::write(root.join("assets/mask.2d.wesl.meta"), format!(
        r#"AssetMeta(id: "{shader}", importer: "nara.shader-2d", settings: (features: {{"BOOST": {enabled}}}))"#)).unwrap()
    };
    toggle(true);
    let mut sprite = sprite_entity(entity_id(1), 0, None);
    sprite
        .set(&SpriteSource {
            material: Some(material),
            ..Default::default()
        })
        .unwrap();
    let doc = document(vec![sprite]);
    let source = DirAssetSource::new(root).unwrap();
    let load = |old: &PreviewAssets| PreviewAssets::load(&doc, &source, &scan(root), old).unwrap();
    let first = load(&PreviewAssets::default());
    let check = |assets: &PreviewAssets, expected: &str| {
        let wgsl = assets
            .material(material)
            .unwrap()
            .generation()
            .shader()
            .user_source();
        assert!(!wgsl.contains("import package"));
        assert!(wgsl.contains(expected), "{wgsl}");
    };
    check(&first, "0.25");
    let mut scene = PreviewScene::new().unwrap();
    scene.install_document(&doc, Some(&first)).unwrap();
    let product = AssetProductRef::primary(texture);
    let handle = scene
        .world()
        .resource::<AssetServer>()
        .get_product_handle::<ImageAsset>(product)
        .unwrap();
    let hash = |scene: &PreviewScene| {
        scene
            .world()
            .resource::<Assets<ImageAsset>>()
            .get(handle)
            .unwrap()
            .content_hash()
    };
    let original = hash(&scene);
    fs::write(
        root.join("assets/mask.png.meta"),
        format!(r#"AssetMeta(id: "{texture}", importer: "nara.image", settings: (srgb: false))"#),
    )
    .unwrap();
    let updated = load(&first);
    assert!(!first.same_content(&updated));
    scene.install_document(&doc, Some(&updated)).unwrap();
    assert_ne!(original, hash(&scene));
    fs::write(
        root.join("assets/tuning.wesl"),
        "fn gain() -> f32 { return 0.75; }",
    )
    .unwrap();
    let changed = load(&updated);
    assert!(!updated.same_content(&changed));
    check(&changed, "0.75");
    toggle(false);
    let disabled = load(&changed);
    assert!(!disabled.same_content(&changed));
    check(&disabled, "return 1.0;");
}

#[test]
fn prepared_material_reloads_use_shader_identity_and_keep_the_last_good_binding() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let image_id = asset_id(1);
    let material_id = asset_id(2);
    let shader_id = asset_id(3);
    let material = "assets/sprite.mat2d.ron";
    let shader = "assets/sprite.2d.wgsl";
    let shader_code = "fn material_fragment(sampled: vec4<f32>, tint: vec4<f32>, uv: vec2<f32>) -> vec4<f32> { return sampled * tint * material_parameters.color; }";
    write_image(root, "assets/sprite.png", image_id, PNG);
    fs::write(
        root.join(material),
        format!("Material2d(shader: \"{shader_id}\", parameters: {{\"color\": Vec4((1.0,1.0,1.0,1.0))}})"),
    )
    .unwrap();
    write_sidecar(root, material, material_id, "nara.material-2d");
    fs::write(root.join(shader), shader_code).unwrap();
    write_sidecar(root, shader, shader_id, "nara.shader-2d");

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
        .get::<ShaderMaterial2d>(entity)
        .unwrap()
        .clone();

    fs::write(root.join(shader), "invalid WGSL").unwrap();
    let Err(error) = PreviewAssets::load(&document, &source, &scan(root), &original) else {
        panic!("invalid WGSL was accepted");
    };
    assert!(matches!(&error, PreviewError::Material(details) if details.path == shader));
    assert!(error.source().unwrap().is::<Material2dAssetError>());
    assert_eq!(
        scene.runtime.world().get::<ShaderMaterial2d>(entity),
        Some(&binding)
    );
    assert_eq!(scene.images[&image_id].handle, handle);

    let moved = "assets/moved.2d.wgsl";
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
        format!("Material2d(shader: \"{shader_id}\", parameters: {{\"color\": Vec4((0.4,1.0,1.0,1.0))}})"),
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
        .get::<ShaderMaterial2d>(entity)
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
        Err(PreviewError::DecodeImage(details)) if details.path == new_path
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
        Err(PreviewError::InvalidImageAssetKind { id: actual, path, .. })
            if actual == id && path == new_path
    ));
    assert_eq!(scene.images[&id].handle, handle);
    assert_eq!(scene.runtime.world().resource::<RealTime>().frame, frame);
}

#[test]
fn switching_preview_pipelines_keeps_view_ids_separate_and_cuts_pbr_history() {
    let mut scene = PreviewScene::new().unwrap();
    let size = PanelSize::new(640., 360.).unwrap();
    let extent = Extent2d::new(640, 360).unwrap();
    let flat = ViewportCamera2D::new(size, WorldPoint(Vec2::ZERO), 1.).unwrap();
    let pbr = ViewportCamera3D::new(size, Vec3::Z * 5., Vec3::ZERO, Default::default()).unwrap();
    let mut last_cut = None;
    for _ in 0..2 {
        let input = scene.render_input(flat, extent).unwrap();
        let [view] = input.packet().views() else {
            panic!("expected one flat preview")
        };
        assert!(view.mapping_2d().is_some());
        let flat_id = view.id;
        let input = scene
            .render_input_3d(pbr, extent, CameraShading3d::Lit, &[])
            .unwrap();
        let [view] = input.packet().views() else {
            panic!("expected one PBR preview")
        };
        assert!(view.mapping_3d().is_some());
        assert_ne!(view.id, flat_id);
        let cut = scene
            .world()
            .get::<Camera>(scene.shaded.camera)
            .unwrap()
            .pbr()
            .unwrap()
            .history_cut;
        assert_ne!(last_cut, cut);
        last_cut = cut;
    }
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
        let extent = crate::physical_extent(&camera, scale).unwrap();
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
        row.set(&Transform {
            translation: position,
            ..Transform::IDENTITY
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
    camera.set(&CameraSource::pbr_3d()).unwrap();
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
        nara_editor_viewport::viewport3d::PickCandidate3D::new(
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
        .set(&Transform::from_translation(Vec3::X))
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
        .set(&Transform::from_translation(Vec3::X))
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
            .get::<GlobalTransform>(primitive)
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
        Some(PreviewError::Model { .. })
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
            matches!(result, Err(PreviewError::Geometry(_))),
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
    parent.set(&Transform::IDENTITY).unwrap();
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
        Err(PreviewError::Asset(_))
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
        let global = world.get::<GlobalTransform>(entity).unwrap().affine();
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

#[test]
fn audit2d_preview_mirrors_sprite_orientation_and_normal_strength() {
    let id = entity_id(311);
    let mut row = sprite_entity(id, 2, None);
    let mut source = row.typed::<SpriteSource>().unwrap().unwrap();
    source.flip_x = true;
    source.flip_y = true;
    source.normal_scale = 0.375;
    row.set(&source).unwrap();
    let mut scene = PreviewScene::new().unwrap();
    scene.set_document(&document(vec![row]), None).unwrap();
    let sprite = scene.world().get::<Sprite>(scene.entities[&id]).unwrap();
    assert_eq!(
        (sprite.flip_x, sprite.flip_y, sprite.normal_scale),
        (source.flip_x, source.flip_y, source.normal_scale)
    );
}

#[test]
fn audit2d_preview_keeps_slice_and_blend_before_image_residency() {
    use nara_render_2d::material::{AlphaMode, BlendMode};
    use nara_render_2d::sprite::{NineSlice, SpriteScaleMode};

    let id = entity_id(312);
    let mut row = sprite_entity(id, 3, None);
    let mut source = row.typed::<SpriteSource>().unwrap().unwrap();
    source.slice = Some(nara_core::Vec4::new(1.0, 2.0, 3.0, 4.0));
    source.additive = true;
    row.set(&source).unwrap();
    let mut scene = PreviewScene::new().unwrap();
    scene.set_document(&document(vec![row]), None).unwrap();
    let sprite = scene.world().get::<Sprite>(scene.entities[&id]).unwrap();
    assert_eq!(
        (sprite.scale_mode, sprite.material.alpha_mode),
        (
            SpriteScaleMode::Sliced(NineSlice::new(1.0, 2.0, 3.0, 4.0)),
            AlphaMode::Blend(BlendMode::Additive),
        )
    );
}

#[test]
fn audit2d_preview_installs_authored_point_light() {
    let id = entity_id(313);
    let mut row = SceneEntity::new(id, "Lamp");
    let light = nara_render_data::PointLight2d::default().with_radius(37.0);
    row.set(&Transform::from_xy(4.0, 5.0)).unwrap();
    row.set(&light).unwrap();
    let mut scene = PreviewScene::new().unwrap();
    scene.set_document(&document(vec![row]), None).unwrap();
    assert_eq!(
        scene
            .world()
            .get::<nara_render_data::PointLight2d>(scene.entities[&id]),
        Some(&light)
    );
}

#[test]
fn incremental_and_full_preview_sync_preserve_sprite_flip_slice_blend_and_normal_map() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let albedo = asset_id(320);
    let normal = asset_id(321);
    write_image(root, "assets/albedo.png", albedo, PNG);
    let normal_path = root.join("assets/normal.png");
    fs::write(&normal_path, PNG).unwrap();
    fs::write(
        root.join("assets/normal.png.meta"),
        format!(
            r#"AssetMeta(id:"{normal}",importer:"nara.image",settings:(srgb:false,normal_map:true))"#
        ),
    )
    .unwrap();
    let source = DirAssetSource::new(root).unwrap();
    let db = scan(root);

    let id = entity_id(320);
    let mut row = sprite_entity(id, 4, Some(albedo));
    let mut sprite_src = row.typed::<SpriteSource>().unwrap().unwrap();
    sprite_src.flip_x = false;
    sprite_src.flip_y = true;
    sprite_src.normal_map = Some(AssetProductRef::primary(normal));
    sprite_src.normal_scale = 0.625;
    sprite_src.slice = Some(nara_core::Vec4::new(2.0, 4.0, 6.0, 8.0));
    sprite_src.additive = true;
    row.set(&sprite_src).unwrap();

    let mut doc = document(vec![row]);
    let assets = PreviewAssets::load(&doc, &source, &db, &PreviewAssets::default()).unwrap();
    assert!(assets.errors.is_empty(), "{:?}", assets.errors);

    let mut scene = PreviewScene::new().unwrap();
    scene.install_document(&doc, Some(&assets)).unwrap();
    let initial_rebuilds = scene.full_rebuilds;
    let entity = scene.entities[&id];
    let normal_handle = scene.images[&normal].handle;
    let installed = scene.world().get::<Sprite>(entity).unwrap();
    assert_eq!(
        (
            installed.flip_x,
            installed.flip_y,
            installed.normal_map,
            installed.normal_scale,
            installed.scale_mode,
            installed.material.alpha_mode,
        ),
        (
            false,
            true,
            Some(normal_handle),
            0.625,
            SpriteScaleMode::Sliced(NineSlice::new(2.0, 4.0, 6.0, 8.0)),
            AlphaMode::Blend(BlendMode::Additive),
        )
    );

    sprite_src.flip_x = true;
    sprite_src.flip_y = false;
    sprite_src.normal_scale = 1.75;
    sprite_src.slice = None;
    sprite_src.additive = false;
    doc.entities[0].set(&sprite_src).unwrap();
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
    assert_eq!(scene.full_rebuilds, initial_rebuilds);
    let updated = scene.world().get::<Sprite>(entity).unwrap();
    assert_eq!(
        (
            updated.flip_x,
            updated.flip_y,
            updated.normal_map,
            updated.normal_scale,
            updated.scale_mode,
            updated.material.alpha_mode,
        ),
        (
            true,
            false,
            Some(normal_handle),
            1.75,
            SpriteScaleMode::Stretch,
            AlphaMode::Blend(BlendMode::Straight),
        )
    );
}

#[test]
fn preview_2d_lighting_updates_removes_and_surfaces_support_manifest() {
    use nara_editor_viewport::viewport::Preview2dSupportLevel;
    use nara_reflect::ComponentTypeId;
    use nara_render_2d::lighting::capture_lighting_2d;
    use nara_render_data::ParticleEmitter2d;

    let [lamp_id, blocker_id, fx_id] = [330, 331, 332].map(entity_id);
    let mut lamp = SceneEntity::new(lamp_id, "Lamp");
    let initial_point = PointLight2d::default()
        .with_radius(48.0)
        .with_intensity(1.5);
    let spot = SpotLight2d::default().with_radius(72.0);
    let shadow = LightShadow2d::default().with_source_radius(3.0);
    let ambient = Lighting2d {
        ambient: Color::rgb(0.25, 0.3, 0.4),
    };
    lamp.set(&Transform::from_xy(10.0, 12.0)).unwrap();
    lamp.set(&initial_point).unwrap();
    lamp.set(&spot).unwrap();
    lamp.set(&shadow).unwrap();
    lamp.set(&ambient).unwrap();

    let mut blocker = SceneEntity::new(blocker_id, "Wall");
    let occluder = LightOccluder2d::rect(Vec2::new(24.0, 8.0));
    let polygon = LightOccluderShape2d::polygon(vec![
        Vec2::new(-12.0, -4.0),
        Vec2::new(12.0, -4.0),
        Vec2::new(0.0, 8.0),
    ])
    .unwrap();
    blocker.set(&Transform::from_xy(20.0, 12.0)).unwrap();
    blocker.set(&occluder).unwrap();
    blocker.set(&polygon).unwrap();
    blocker.set(&Unlit2d).unwrap();

    let mut fx = SceneEntity::new(fx_id, "Sparks");
    fx.set(&Transform::IDENTITY).unwrap();
    fx.set(&ParticleEmitter2d::default()).unwrap();

    let mut doc = document(vec![lamp, blocker, fx]);
    let assets = PreviewAssets::default();
    let mut scene = PreviewScene::new().unwrap();
    scene.install_document(&doc, Some(&assets)).unwrap();
    let initial_rebuilds = scene.full_rebuilds;

    let lamp_entity = scene.entities[&lamp_id];
    let blocker_entity = scene.entities[&blocker_id];
    assert_eq!(
        scene.world().get::<PointLight2d>(lamp_entity),
        Some(&initial_point)
    );
    assert_eq!(scene.world().get::<SpotLight2d>(lamp_entity), Some(&spot));
    assert_eq!(
        scene.world().get::<LightShadow2d>(lamp_entity),
        Some(&shadow)
    );
    assert_eq!(
        scene.world().get::<Lighting2d>(scene.camera),
        Some(&ambient)
    );
    assert_eq!(
        scene.world().get::<LightOccluder2d>(blocker_entity),
        Some(&occluder)
    );
    assert_eq!(
        scene.world().get::<LightOccluderShape2d>(blocker_entity),
        Some(&polygon)
    );
    assert_eq!(scene.world().get::<Unlit2d>(blocker_entity), Some(&Unlit2d));

    let captured = capture_lighting_2d(scene.world()).expect("2D lighting snapshot");
    assert_eq!(captured.point_lights().len(), 1);
    assert_eq!(captured.point_lights()[0].radius, 48.0);
    assert_eq!(captured.spot_lights().len(), 1);
    assert_eq!(captured.occluders().len(), 1);

    let report = scene.support_2d();
    assert!(report.has_unsupported());
    assert_eq!(report.unsupported.len(), 1);
    assert_eq!(
        report.unsupported[0].component_id,
        ParticleEmitter2d::COMPONENT_ID
    );
    assert_eq!(report.unsupported[0].entity_ids, vec![fx_id]);
    assert_eq!(
        report.unsupported[0].support,
        Preview2dSupportLevel::PlayOnly
    );

    // Incremental radius update updates preview ECS and extracted lighting without full rebuild.
    let resized = initial_point.with_radius(112.0);
    doc.entities[0].set(&resized).unwrap();
    scene
        .install_changes(
            &doc,
            &assets,
            &SceneChangeSet {
                updated: vec![lamp_id],
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(scene.full_rebuilds, initial_rebuilds);
    assert_eq!(
        scene.world().get::<PointLight2d>(lamp_entity),
        Some(&resized)
    );
    let resized_capture = capture_lighting_2d(scene.world()).expect("resized lighting snapshot");
    assert_eq!(resized_capture.point_lights()[0].radius, 112.0);

    // Hiding the entity with Lighting2d clears the preview camera ambient; unhiding restores it.
    assert!(!scene.sync_hidden(&[lamp_id].into()).unwrap());
    assert_eq!(scene.world().get::<Lighting2d>(scene.camera), None);
    assert!(!scene.sync_hidden(&Default::default()).unwrap());
    assert_eq!(
        scene.world().get::<Lighting2d>(scene.camera),
        Some(&ambient)
    );

    // Undo / removal cleans up components and restores camera ambient + support report.
    doc.entities[0]
        .components
        .remove(&ComponentTypeId::new(PointLight2d::COMPONENT_ID));
    doc.entities[0]
        .components
        .remove(&ComponentTypeId::new(Lighting2d::COMPONENT_ID));
    doc.entities[1]
        .components
        .remove(&ComponentTypeId::new(LightOccluderShape2d::COMPONENT_ID));
    doc.entities[1]
        .components
        .remove(&ComponentTypeId::new(LightOccluder2d::COMPONENT_ID));
    doc.entities.pop();
    scene
        .install_changes(
            &doc,
            &assets,
            &SceneChangeSet {
                updated: vec![lamp_id, blocker_id],
                removed: vec![fx_id],
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(scene.world().get::<PointLight2d>(lamp_entity), None);
    assert_eq!(scene.world().get::<Lighting2d>(scene.camera), None);
    assert_eq!(scene.world().get::<LightOccluder2d>(blocker_entity), None);
    assert_eq!(
        scene.world().get::<LightOccluderShape2d>(blocker_entity),
        None
    );
    assert!(!scene.support_2d().has_unsupported());
}

#[test]
fn ktx2_preview_decodes_and_retains_last_valid_with_diagnostic_on_corrupt_edit() {
    use crate::assets::encode_test_ktx2;
    use nara_asset::image::{
        ImageColorSpace, ImageExtent, ImageFormat, encode_rgba8_to_mobile_mip,
    };

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let rgba_id = asset_id(340);
    let etc2_id = asset_id(341);

    let rgba_pixels = [200u8, 120, 40, 255].repeat(16);
    let rgba_ktx2 = encode_test_ktx2(ImageExtent::new(4, 4), 43, &[&rgba_pixels]);
    let etc2_blocks = encode_rgba8_to_mobile_mip(
        ImageFormat::Etc2Rgba8UnormSrgb,
        ImageExtent::new(4, 4),
        &rgba_pixels,
    )
    .unwrap();
    let etc2_ktx2 = encode_test_ktx2(ImageExtent::new(4, 4), 152, &[&etc2_blocks]);

    write_image(root, "assets/albedo.ktx2", rgba_id, &rgba_ktx2);
    write_image(root, "assets/mobile.ktx2", etc2_id, &etc2_ktx2);
    let source = DirAssetSource::new(root).unwrap();
    let db = scan(root);

    let [e1, e2] = [entity_id(340), entity_id(341)];
    let doc = document(vec![
        sprite_entity(e1, 0, Some(rgba_id)),
        sprite_entity(e2, 1, Some(etc2_id)),
    ]);

    let valid = PreviewAssets::load(&doc, &source, &db, &PreviewAssets::default()).unwrap();
    assert!(valid.errors.is_empty(), "{:?}", valid.errors);
    assert_eq!(valid.images[&rgba_id].format(), ImageFormat::Rgba8);
    assert_eq!(valid.images[&rgba_id].color_space(), ImageColorSpace::Srgb);
    assert_eq!(valid.images[&rgba_id].pixels(), rgba_pixels.as_slice());
    assert_eq!(
        valid.images[&etc2_id].format(),
        ImageFormat::Etc2Rgba8UnormSrgb
    );
    let original_hash = valid.images[&rgba_id].content_hash();

    let mut scene = PreviewScene::new().unwrap();
    scene.install_document(&doc, Some(&valid)).unwrap();
    let handle = scene.images[&rgba_id].handle;
    assert_eq!(
        scene
            .world()
            .get::<Sprite>(scene.entities[&e1])
            .unwrap()
            .material
            .texture,
        Some(nara_asset::TextureRef::Image(
            nara_asset::AssetSlot::Handle(handle)
        ))
    );

    // Corrupting the KTX2 retains the last valid preview image and records a structured diagnostic.
    fs::write(root.join("assets/albedo.ktx2"), b"corrupt ktx2 bytes").unwrap();
    let degraded = PreviewAssets::load(&doc, &source, &db, &valid).unwrap();
    assert!(matches!(
        degraded.diagnostics().next(),
        Some(PreviewError::DecodeKtx2(details)) if details.path == "assets/albedo.ktx2"
    ));
    assert_eq!(degraded.images[&rgba_id].content_hash(), original_hash);
    assert_eq!(degraded.images[&rgba_id].pixels(), rgba_pixels.as_slice());
    scene.install_document(&doc, Some(&degraded)).unwrap();
    assert_eq!(scene.images[&rgba_id].handle, handle);

    // First-load corrupt KTX2 records a diagnostic and installs the sprite without crashing.
    let cold_corrupt = PreviewAssets::load(&doc, &source, &db, &PreviewAssets::default()).unwrap();
    assert!(matches!(
        cold_corrupt.diagnostics().next(),
        Some(PreviewError::DecodeKtx2(details)) if details.path == "assets/albedo.ktx2"
    ));
    assert!(!cold_corrupt.images.contains_key(&rgba_id));
    let mut cold_scene = PreviewScene::new().unwrap();
    cold_scene
        .install_document(&doc, Some(&cold_corrupt))
        .unwrap();
    assert!(
        cold_scene
            .world()
            .get::<Sprite>(cold_scene.entities[&e1])
            .unwrap()
            .material
            .texture
            .is_none()
    );
}

#[test]
fn tileset_preview_adapter_unifies_native_tiled_and_ldtk_with_fallback() {
    use crate::assets::encode_test_ktx2;
    use nara_asset::image::ImageExtent;
    use nara_reflect::PackedU16;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let atlas_id = asset_id(350);
    let native_id = asset_id(351);
    let tiled_id = asset_id(352);
    let ldtk_id = asset_id(353);

    // Shared 32x16 KTX2 atlas (2 columns x 1 row of 16x16 tiles) proving image+tileset interoperability.
    let atlas_rgba = [90u8, 180, 110, 255].repeat(32 * 16);
    let atlas_ktx2 = encode_test_ktx2(ImageExtent::new(32, 16), 43, &[&atlas_rgba]);
    write_image(root, "assets/atlas.ktx2", atlas_id, &atlas_ktx2);

    fs::create_dir_all(root.join("assets/sets")).unwrap();
    fs::create_dir_all(root.join("assets/maps")).unwrap();
    fs::write(
        root.join("assets/sets/ground.tileset.ron"),
        format!(
            r#"TileSet(
    image: "{atlas_id}",
    layout: (tile_size: (16.0, 16.0), columns: 2, rows: 1),
    sampler: (min_filter: nearest, mag_filter: nearest, mipmap_filter: nearest, address_mode_u: clamp_to_edge, address_mode_v: clamp_to_edge),
    tiles: [(), ()],
    animations: [(tile_id: 0, frames: [(tile_id: 0, duration_ms: 100), (tile_id: 1, duration_ms: 100)])],
)"#
        ),
    )
    .unwrap();
    write_sidecar(
        root,
        "assets/sets/ground.tileset.ron",
        native_id,
        nara_asset::TILESET_IMPORTER,
    );

    let tiled_json = r#"{
        "orientation": "orthogonal",
        "infinite": false,
        "width": 2,
        "height": 1,
        "tilewidth": 16,
        "tileheight": 16,
        "tilesets": [{
            "firstgid": 1,
            "name": "ground",
            "image": "../atlas.ktx2",
            "tilewidth": 16,
            "tileheight": 16,
            "columns": 2,
            "tilecount": 2,
            "tiles": [{"id":0,"animation":[{"tileid":0,"duration":100},{"tileid":1,"duration":100}]}],
            "imagewidth": 32,
            "imageheight": 16
        }],
        "layers": [{
            "id": 1,
            "name": "floor",
            "type": "tilelayer",
            "data": [1, 2]
        }]
    }"#;
    fs::write(root.join("assets/maps/room.tmj"), tiled_json).unwrap();
    write_sidecar(
        root,
        "assets/maps/room.tmj",
        tiled_id,
        nara_asset::TILED_IMPORTER,
    );

    let ldtk_json = r#"{
        "defs": {
            "tilesets": [{
                "uid": 1,
                "identifier": "ground",
                "relPath": "../atlas.ktx2",
                "tileGridSize": 16,
                "pxWid": 32,
                "pxHei": 16,
                "padding": 0,
                "spacing": 0
            }]
        },
        "levels": []
    }"#;
    fs::write(root.join("assets/maps/world.ldtk"), ldtk_json).unwrap();
    write_sidecar(
        root,
        "assets/maps/world.ldtk",
        ldtk_id,
        nara_asset::LDTK_IMPORTER,
    );

    let map_row = |id: EntityUuid, tileset: AssetId| {
        let mut row = SceneEntity::new(id, "Map");
        row.set(&Transform::IDENTITY).unwrap();
        row.set(&TilemapSource {
            tileset,
            tile_size: Vec2::splat(16.0),
            width: 2,
            height: 1,
            origin_x: 0,
            origin_y: 0,
            layer: 0,
            cells: PackedU16(vec![1, 2]),
        })
        .unwrap();
        let mut plane = nara_scene::components::TileOrientations::default();
        plane.set(1, true, false, 1);
        row.set(&plane).unwrap();
        row
    };
    let [e_native, e_tiled, e_ldtk] = [351, 352, 353].map(entity_id);
    let doc = document(vec![
        map_row(e_native, native_id),
        map_row(e_tiled, tiled_id),
        map_row(e_ldtk, ldtk_id),
    ]);
    let source = DirAssetSource::new(root).unwrap();
    let db = scan(root);

    let assets = PreviewAssets::load(&doc, &source, &db, &PreviewAssets::default()).unwrap();
    assert!(assets.errors.is_empty(), "{:?}", assets.errors);
    assert_eq!(assets.tilesets[&native_id], assets.tilesets[&tiled_id]);
    let mut static_set = assets.tilesets[&tiled_id].clone();
    static_set.animations.clear();
    assert_eq!(static_set, assets.tilesets[&ldtk_id]);

    let mut scene = PreviewScene::new().unwrap();
    scene.install_document(&doc, Some(&assets)).unwrap();
    for id in [native_id, tiled_id] {
        let visual = &scene.tilesets[&id].visual;
        assert_eq!(visual.resolve_animated_tile(0, 0), 0);
        assert_eq!(visual.resolve_animated_tile(0, 100), 1);
        assert_eq!(visual.resolve_animated_tile(0, 200), 0);
    }
    for entity_uuid in [e_native, e_tiled, e_ldtk] {
        let tilemap = scene
            .world()
            .get::<Tilemap>(scene.entities[&entity_uuid])
            .expect("hydrated preview tilemap");
        assert!(tilemap.tileset.is_some());
        let last = tilemap.get_cell(TileCoord::new(1, 0)).unwrap();
        assert!(last.flip_x && !last.flip_y);
        assert_eq!(last.rotation, nara_render_2d::tilemap::TileRotation::Ccw90);
    }

    // Corrupting the Tiled map keeps the last valid cached tileset and surfaces a diagnostic.
    fs::write(root.join("assets/maps/room.tmj"), b"{broken json").unwrap();
    let degraded = PreviewAssets::load(&doc, &source, &db, &assets).unwrap();
    assert!(matches!(
        degraded.diagnostics().next(),
        Some(PreviewError::Tilemap(message)) if message.contains("room.tmj")
    ));
    assert_eq!(degraded.tilesets[&tiled_id], assets.tilesets[&tiled_id]);
    scene.install_document(&doc, Some(&degraded)).unwrap();
    assert!(
        scene
            .world()
            .get::<Tilemap>(scene.entities[&e_tiled])
            .expect("retained preview tilemap")
            .tileset
            .is_some()
    );
}

#[test]
fn preview_uses_authored_sprite_layout_and_scaled_open_path() {
    use nara_scene::components::{ColliderGeometrySource, ColliderShapeSource};
    let id = entity_id(1);
    let mut row = sprite_entity(id, 0, None);
    row.set(&Transform::from_xy(4.0, 5.0).with_scale(Vec3::new(2.0, 3.0, 1.0)))
        .unwrap();
    row.set(&SpriteSource {
        anchor: Some(Vec2::new(0.0, -0.5)),
        y_sort_offset: Some(-2.0),
        sort_group: Some(4),
        source_rect: Some(nara_core::Vec4::new(0.25, 0.0, 0.5, 1.0)),
        flip_x: true,
        ..Default::default()
    })
    .unwrap();
    row.set(&ColliderGeometrySource {
        shape: ColliderShapeSource::Polyline {
            vertices: vec![Vec2::ZERO, Vec2::ONE, Vec2::Y],
        },
    })
    .unwrap();
    let mut scene = PreviewScene::new().unwrap();
    scene.set_document(&document(vec![row]), None).unwrap();
    let sprite = scene.world().get::<Sprite>(scene.entities[&id]).unwrap();
    assert_eq!(sprite.anchor.normalized, Vec2::new(0.0, -0.5));
    assert_eq!(sprite.y_sort_anchor, Some(Vec2::new(0.0, -2.0)));
    assert_eq!(sprite.texture_region.unwrap().size, Vec2::new(0.5, 1.0));
    assert!(sprite.flip_x);
    assert_eq!(sprite.sort_key, 4);
    let mut overlay = OverlayFrame::default();
    scene.append_colliders(&mut overlay, OverlayStroke::new(Color::WHITE, 1.0));
    assert_eq!(overlay.primitives.len(), 2);
    assert!(
        matches!(&overlay.primitives[0], OverlayPrimitive::Line { from, to, .. }
        if *from == Vec2::new(4.0, 5.0) && *to == Vec2::new(6.0, 8.0))
    );
}

#[test]
fn game_camera_mode_disables_studio_fill_and_never_mutates_scene_document() {
    use nara_editor_viewport::viewport::{Preview3dCameraStatus, Preview3dViewMode};
    use nara_render_3d::{OutlineSettings3d, ProceduralSky};

    let room_id = entity_id(401);
    let mut room = SceneEntity::new(room_id, "Unlit Room");
    room.set(&Transform::IDENTITY).unwrap();
    room.set(&Collider3dSource::default()).unwrap();

    let doc = document(vec![room]);
    let snapshot_before = doc.clone();
    let mut scene = PreviewScene::new().unwrap();
    scene.install_document(&doc, None).unwrap();

    // Default Studio mode illuminates an unlit room via studio helper lights and enables outlines.
    assert_eq!(scene.view_mode_3d(), Preview3dViewMode::Studio);
    assert!(scene.parity_3d().studio_fill_active);
    assert_eq!(scene.parity_3d().authored_light_count, 0);
    assert_eq!(scene.parity_3d().proxies.len(), 1);
    assert!(matches!(
        scene.parity_3d().camera,
        Preview3dCameraStatus::NoAuthoredCamera { .. }
    ));
    assert!(
        scene
            .world()
            .get::<DirectionalLight>(scene.shaded.studio)
            .is_some()
    );
    assert!(
        scene
            .world()
            .get::<AmbientLight>(scene.shaded.studio)
            .is_some()
    );
    assert!(
        scene
            .world()
            .get::<ProceduralSky>(scene.shaded.camera)
            .is_some()
    );
    assert!(
        scene
            .world()
            .get::<OutlineSettings3d>(scene.shaded.camera)
            .unwrap()
            .enabled
    );

    // Switching to GameCamera removes ALL implicit studio fill lights, fallback sky, and outlines.
    scene
        .set_view_mode_3d(Preview3dViewMode::GameCamera)
        .unwrap();
    assert_eq!(scene.view_mode_3d(), Preview3dViewMode::GameCamera);
    assert!(!scene.parity_3d().studio_fill_active);
    assert!(
        scene
            .world()
            .get::<DirectionalLight>(scene.shaded.studio)
            .is_none()
    );
    assert!(
        scene
            .world()
            .get::<AmbientLight>(scene.shaded.studio)
            .is_none()
    );
    assert!(
        scene
            .world()
            .get::<ProceduralSky>(scene.shaded.camera)
            .is_none()
    );
    assert!(
        !scene
            .world()
            .get::<OutlineSettings3d>(scene.shaded.camera)
            .unwrap()
            .enabled
    );

    let studio_cam = ViewportCamera3D::new(
        PanelSize::new(640.0, 360.0).unwrap(),
        Vec3::new(0.0, 2.0, 6.0),
        Vec3::ZERO,
        Default::default(),
    )
    .unwrap();
    let extent = Extent2d::new(640, 360).unwrap();
    scene
        .render_input_3d(studio_cam, extent, CameraShading3d::Lit, &[room_id])
        .unwrap();
    assert_eq!(
        scene
            .world()
            .get::<Camera>(scene.shaded.camera)
            .unwrap()
            .clear_color,
        Some(Color::BLACK)
    );
    assert!(
        scene
            .world()
            .get::<DirectionalLight>(scene.shaded.studio)
            .is_none()
    );

    // Returning to Studio restores fill lighting, fallback sky, and outline settings cleanly.
    scene.set_view_mode_3d(Preview3dViewMode::Studio).unwrap();
    assert!(scene.parity_3d().studio_fill_active);
    assert!(
        scene
            .world()
            .get::<DirectionalLight>(scene.shaded.studio)
            .is_some()
    );
    assert!(
        scene
            .world()
            .get::<AmbientLight>(scene.shaded.studio)
            .is_some()
    );
    assert!(
        scene
            .world()
            .get::<ProceduralSky>(scene.shaded.camera)
            .is_some()
    );
    assert!(
        scene
            .world()
            .get::<OutlineSettings3d>(scene.shaded.camera)
            .unwrap()
            .enabled
    );
    // Studio helper lights must never leak into the authored SceneDocument.
    assert_eq!(scene.document.as_ref(), Some(&snapshot_before));
}

#[test]
fn game_camera_applies_authored_pose_fov_quality_tier_and_reports_parity() {
    use nara_editor_viewport::viewport::{Preview3dCameraStatus, Preview3dViewMode};
    use nara_render_3d::{CameraProjection, MsaaSamples, RenderQualityTier, ShadowConfig3d};
    use nara_render_data::{BloomSettings, DdgiVolume3d};
    use nara_scene::components::ParticleEmitter3dSource;

    let [cam_id, lamp_id, proxy_id, missing_model_id, fx_id] =
        [410, 411, 412, 413, 414].map(entity_id);
    let cam_pose = Transform::from_xyz(3.0, 2.5, 7.0).looking_at(Vec3::ZERO, Vec3::Y);
    let custom_clear = Color::rgb(0.05, 0.08, 0.14);
    let authored_fov = 42.0_f32.to_radians();

    let mut cam = SceneEntity::new(cam_id, "Hero Cam");
    cam.set(&cam_pose).unwrap();
    cam.set(&CameraSource {
        enabled: true,
        order: 0,
        clear_color: Some(custom_clear),
        aspect_ratio: Some(16.0 / 9.0),
        msaa_4x: true,

        orthographic_height: None,
        fov_y: authored_fov,
        near: 0.25,
        far: Some(120.0),
        ..CameraSource::pbr_3d()
    })
    .unwrap();
    cam.set(&RenderLayers::layer(2)).unwrap();
    cam.set(&BloomSettings::default()).unwrap();

    let mut lamp = SceneEntity::new(lamp_id, "Key Lamp");
    lamp.set(&Transform::from_xyz(0.0, 4.0, 2.0)).unwrap();
    lamp.set(&PointLight::default()).unwrap();

    let mut proxy = SceneEntity::new(proxy_id, "Crate Proxy");
    proxy.set(&Transform::IDENTITY).unwrap();
    proxy.set(&Collider3dSource::default()).unwrap();

    let missing_ref = AssetProductRef::primary(asset_id(413));
    let mut missing = SceneEntity::new(missing_model_id, "Pending Prop");
    missing.set(&Transform::from_xyz(-2.0, 0.0, 0.0)).unwrap();
    missing
        .set(&ModelScene3dSource {
            model: missing_ref,
            material: None,
            enable_cameras: false,
            enable_shadows: false,
            animation_root: None,
            collider: "none".into(),
        })
        .unwrap();

    let mut fx = SceneEntity::new(fx_id, "Vault FX");
    fx.set(&Transform::IDENTITY).unwrap();
    fx.set(&ParticleEmitter3dSource::default()).unwrap();
    fx.set(&DdgiVolume3d::default()).unwrap();

    let doc = document(vec![cam, lamp, proxy, missing, fx]);
    let mut scene = PreviewScene::new().unwrap();
    scene
        .install_document(&doc, Some(&PreviewAssets::default()))
        .unwrap();
    scene.set_quality_3d(RenderQualityTier::Low).unwrap();
    scene
        .set_view_mode_3d(Preview3dViewMode::GameCamera)
        .unwrap();

    let studio_cam = ViewportCamera3D::new(
        PanelSize::new(800.0, 520.0).unwrap(),
        Vec3::new(10.0, 9.0, 12.0),
        Vec3::ZERO,
        Default::default(),
    )
    .unwrap();
    let extent = Extent2d::new(800, 520).unwrap();
    scene
        .render_input_3d(studio_cam, extent, CameraShading3d::Wireframe, &[proxy_id])
        .unwrap();

    let camera_entity = scene.shaded.camera;
    let camera_comp = scene.world().get::<Camera>(camera_entity).unwrap();
    assert_eq!(
        camera_comp.projection,
        CameraProjection::Perspective {
            fov_y: authored_fov,
            near: 0.25,
            far: Some(120.0),
        }
    );
    assert_eq!(camera_comp.pbr().unwrap().aspect_ratio, Some(16.0 / 9.0));
    assert_eq!(camera_comp.clear_color, Some(custom_clear));
    assert_eq!(camera_comp.pbr().unwrap().msaa, MsaaSamples::X4);
    assert_eq!(camera_comp.pbr().unwrap().shading, CameraShading3d::Lit);
    assert_eq!(camera_comp.render_layers, RenderLayers::layer(2));
    let actual_pose = scene.world().get::<Transform>(camera_entity).unwrap();
    assert!(
        actual_pose
            .translation
            .abs_diff_eq(cam_pose.translation, 1e-4)
    );
    assert!(
        (actual_pose.rotation * Vec3::NEG_Z).abs_diff_eq(cam_pose.rotation * Vec3::NEG_Z, 1e-4)
    );
    assert_eq!(
        *scene.world().resource::<RenderQualityTier>(),
        RenderQualityTier::Low
    );
    assert_eq!(
        *scene.world().resource::<nara_render_3d::ShadowConfig3d>(),
        ShadowConfig3d::for_quality_tier(RenderQualityTier::Low)
    );

    let parity = scene.parity_3d();
    assert_eq!(parity.view_mode, Preview3dViewMode::GameCamera);
    assert_eq!(parity.quality_tier, RenderQualityTier::Low);
    assert!(!parity.studio_fill_active);
    assert_eq!(
        parity.camera,
        Preview3dCameraStatus::AuthoredEntity {
            entity: cam_id,
            name: "Hero Cam".to_owned(),
            order: 0,
        }
    );
    assert_eq!(parity.authored_light_count, 1);
    assert_eq!(parity.authored_camera_count, 1);
    assert_eq!(parity.proxies.len(), 3);
    let proxy_ids: Vec<EntityUuid> = parity.proxies.iter().map(|entry| entry.entity).collect();
    assert!(proxy_ids.contains(&proxy_id));
    assert!(proxy_ids.contains(&missing_model_id));
    assert!(proxy_ids.contains(&fx_id));
    assert_eq!(parity.missing_products.len(), 1);
    assert_eq!(parity.missing_products[0].product, missing_ref);
    assert_eq!(parity.missing_products[0].kind, "model");
    let skipped_ids: Vec<&str> = parity
        .skipped_components
        .iter()
        .map(|entry| entry.component_id.as_str())
        .collect();
    assert!(skipped_ids.contains(&BloomSettings::COMPONENT_ID));
    assert!(skipped_ids.contains(&DdgiVolume3d::COMPONENT_ID));
    assert!(skipped_ids.contains(&ParticleEmitter3dSource::COMPONENT_ID));

    // Toggling back to Studio restores the orbital Studio camera, shading, and clears camera layers.
    scene.set_view_mode_3d(Preview3dViewMode::Studio).unwrap();
    scene
        .render_input_3d(studio_cam, extent, CameraShading3d::Wireframe, &[proxy_id])
        .unwrap();
    let restored = scene.world().get::<Camera>(camera_entity).unwrap();
    assert_eq!(restored.pbr().unwrap().shading, CameraShading3d::Wireframe);
    assert_eq!(restored.pbr().unwrap().msaa, MsaaSamples::Off);
    assert_eq!(restored.render_layers, RenderLayers::DEFAULT);
    let restored_pose = scene.world().get::<Transform>(camera_entity).unwrap();
    assert!(
        restored_pose
            .translation
            .abs_diff_eq(studio_cam.position(), 1e-4)
    );
}

#[test]
fn model_embedded_light_and_camera_respect_enable_cameras_toggle() {
    use nara_asset::model::{
        ModelAsset, ModelCamera, ModelCameraProjection, ModelLight, ModelLightKind, ModelLocalAxes,
        ModelNode, ModelPrimitive,
    };
    use nara_editor_viewport::viewport::{Preview3dCameraStatus, Preview3dViewMode};
    use nara_render_3d::CameraProjection;

    let model_id = asset_id(420);
    let model_ref = AssetProductRef::primary(model_id);
    let mesh_ref = AssetProductRef::named(model_id, "mesh:0").unwrap();
    let node_id = entity_id(421);
    let entity = entity_id(422);

    let mesh = nara_render_data::geometry::cuboid(Vec3::ONE).unwrap();
    let axes = ModelLocalAxes {
        right: Vec3::X,
        up: Vec3::Y,
        forward: Vec3::NEG_Z,
    };
    let embedded_fov = 50.0_f32.to_radians();
    let model_asset = ModelAsset::new(vec![ModelNode {
        id: node_id,
        name: "WallRig".to_owned(),
        parent: None,
        local_transform: Affine3A::from_translation(Vec3::new(0.0, 1.5, 4.0)),
        primitives: vec![ModelPrimitive {
            mesh: mesh_ref,
            material: None,
        }],
        skin: None,
        morph_weights: None,
        camera: Some(ModelCamera {
            name: Some("WallCam".to_owned()),
            local_axes: axes,
            projection: ModelCameraProjection::Perspective {
                vertical_fov: embedded_fov,
                aspect_ratio: None,
                near: 0.2,
                far: Some(80.0),
            },
        }),
        light: Some(ModelLight {
            name: Some("WallLamp".to_owned()),
            local_axes: axes,
            color: nara_core::LinearRgb::WHITE,
            intensity: 12.0,
            kind: ModelLightKind::Point { range: Some(9.0) },
        }),
    }])
    .unwrap();

    let mut assets = PreviewAssets::default();
    assets.models.insert(
        model_ref,
        crate::assets::PreparedModel::from_model_for_test(
            model_id,
            model_asset,
            HashMap::from([(mesh_ref, (*mesh).clone())]),
        ),
    );

    let mut row = SceneEntity::new(entity, "Wall Model");
    row.set(&Transform::from_xyz(1.0, 0.0, 0.0)).unwrap();
    row.set(&ModelScene3dSource {
        model: model_ref,
        material: None,
        enable_cameras: false,
        enable_shadows: true,
        animation_root: None,
        collider: "none".into(),
    })
    .unwrap();

    let mut doc = document(vec![row]);
    let mut scene = PreviewScene::new().unwrap();
    scene.install_document(&doc, Some(&assets)).unwrap();
    scene
        .set_view_mode_3d(Preview3dViewMode::GameCamera)
        .unwrap();

    // Embedded light is active immediately, while embedded camera waits for enable_cameras = true.
    assert_eq!(scene.parity_3d().authored_light_count, 1);
    assert_eq!(scene.parity_3d().model_light_count, 1);
    assert_eq!(scene.parity_3d().model_camera_count, 0);
    assert!(scene.parity_3d().proxies.is_empty());
    assert!(matches!(
        &scene.parity_3d().camera,
        Preview3dCameraStatus::NoAuthoredCamera { reason } if reason.contains("enable_cameras")
    ));

    // Flip enable_cameras = true and verify the model camera drives GameCamera mode.
    doc.entities[0]
        .set(&ModelScene3dSource {
            model: model_ref,
            material: None,
            enable_cameras: true,
            enable_shadows: true,
            animation_root: None,
            collider: "none".into(),
        })
        .unwrap();
    scene.install_document(&doc, Some(&assets)).unwrap();
    assert_eq!(scene.parity_3d().model_camera_count, 1);
    assert_eq!(
        scene.parity_3d().camera,
        Preview3dCameraStatus::ModelEmbedded {
            entity,
            model_node: node_id,
            name: "WallCam".to_owned(),
        }
    );

    let studio_cam = ViewportCamera3D::new(
        PanelSize::new(640.0, 360.0).unwrap(),
        Vec3::new(0.0, 5.0, 10.0),
        Vec3::ZERO,
        Default::default(),
    )
    .unwrap();
    let extent = Extent2d::new(640, 360).unwrap();
    scene
        .render_input_3d(studio_cam, extent, CameraShading3d::Lit, &[])
        .unwrap();
    let active_cam = scene.world().get::<Camera>(scene.shaded.camera).unwrap();
    assert_eq!(
        active_cam.projection,
        CameraProjection::Perspective {
            fov_y: embedded_fov,
            near: 0.2,
            far: Some(80.0),
        }
    );
    let active_pose = scene.world().get::<Transform>(scene.shaded.camera).unwrap();
    assert!(
        active_pose
            .translation
            .abs_diff_eq(Vec3::new(1.0, 1.5, 4.0), 1e-4)
    );
    let authored = entity_id(423);
    doc.entities.push(SceneEntity::new(authored, "Authored"));
    for (order, enabled, spatial, wins) in [
        (1, true, true, false),
        (0, true, true, true),
        (-1, false, true, false),
        (-1, true, false, false),
        (-1, true, true, true),
    ] {
        let mut source = if spatial {
            CameraSource::pbr_3d()
        } else {
            CameraSource::flat_2d()
        };
        source.enabled = enabled;
        source.order = order;
        doc.entities[1].set(&source).unwrap();
        scene.install_document(&doc, Some(&assets)).unwrap();
        let status = &scene.parity_3d().camera;
        if wins {
            assert!(
                matches!(status,Preview3dCameraStatus::AuthoredEntity{entity,..} if *entity==authored)
            );
        } else {
            assert!(matches!(
                status,
                Preview3dCameraStatus::ModelEmbedded { .. }
            ));
        }
    }
    scene.sync_hidden(&[authored].into()).unwrap();
    assert!(matches!(
        scene.parity_3d().camera,
        Preview3dCameraStatus::ModelEmbedded { .. }
    ));
}

#[test]
fn preview_scene_2d_picking_unifies_sprite_and_tilemap_order_empty_tiles_alpha_masks_and_locks() {
    use nara_asset::{
        image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat, SamplerDescriptor},
        tilemap::{TileAtlasLayout, TileDefinition, TileSetAsset},
    };
    use nara_editor_viewport::viewport::{Pick2dPolicy, PickEntry2D};
    use nara_reflect::PackedU16;

    let lower_map_id = entity_id(101);
    let sprite_id = entity_id(102);
    let upper_map_id = entity_id(103);
    let donut_id = entity_id(104);
    let clipped_id = entity_id(105);
    let locked_id = entity_id(106);
    let donut_image_id = asset_id(104);
    let tileset_id = asset_id(200);

    // 4x4 RGBA8 texture: opaque rim, transparent 2x2 center hole.
    let mut pixels = vec![255u8; 4 * 4 * 4];
    for y in 1..3 {
        for x in 1..3 {
            pixels[(y * 4 + x) * 4 + 3] = 0;
        }
    }
    let donut_image = ImageAsset::new(
        ImageExtent::new(4, 4),
        ImageFormat::Rgba8,
        ImageColorSpace::Srgb,
        pixels,
    )
    .unwrap();
    let mut assets = PreviewAssets::default();
    assets.images.insert(donut_image_id, donut_image);
    assets.tilesets.insert(
        tileset_id,
        TileSetAsset {
            animations: Vec::new(),
            image: donut_image_id,
            layout: TileAtlasLayout::new(Vec2::splat(16.0), 1, 1).unwrap(),
            sampler: SamplerDescriptor::NEAREST_CLAMP,
            tiles: vec![TileDefinition::default()],
            terrains: Vec::new(),
            rules: Vec::new(),
        },
    );

    let tilemap_entity = |id: EntityUuid, layer: i32, cells: Vec<u16>| {
        let mut row = SceneEntity::new(id, "Tilemap");
        row.set(&Transform::IDENTITY).unwrap();
        row.set(&TilemapSource {
            tileset: asset_id(200),
            tile_size: Vec2::splat(16.0),
            width: 2,
            height: 2,
            origin_x: 0,
            origin_y: 0,
            layer,
            cells: PackedU16(cells),
        })
        .unwrap();
        row
    };
    let positioned_sprite = |id: EntityUuid, layer: i32, image: Option<AssetId>| {
        let mut row = SceneEntity::new(id, "Sprite");
        row.set(&Transform::from_xy(16.0, 16.0)).unwrap();
        row.set(&SpriteSource {
            size: Vec2::splat(32.0),
            layer,
            image,
            ..SpriteSource::default()
        })
        .unwrap();
        row
    };

    let lower_map = tilemap_entity(lower_map_id, 0, vec![1, 1, 1, 1]);
    let sprite = positioned_sprite(sprite_id, 1, None);
    let upper_map = tilemap_entity(upper_map_id, 2, vec![1, 0, 1, 1]);
    let donut = positioned_sprite(donut_id, 3, Some(donut_image_id));
    let mut clipped = positioned_sprite(clipped_id, 4, None);
    clipped
        .set(&ClipMask2d {
            size: Vec2::splat(8.0),
            corner_radius: 0.0,
            inverted: false,
        })
        .unwrap();
    let locked = positioned_sprite(locked_id, 5, None);

    let mut doc = document(vec![lower_map, sprite, upper_map, donut, clipped, locked]);
    let mut scene = PreviewScene::new().unwrap();
    scene.install_document(&doc, Some(&assets)).unwrap();

    let mut entries: Vec<PickEntry2D> = Vec::new();
    scene.collect_pick_entries(|id| id == locked_id, &mut entries);
    let policy = Pick2dPolicy::default();

    for (center, zoom) in [
        (Vec2::splat(16.0), 1.0_f32),
        (Vec2::new(10.0, 18.0), 2.5),
        (Vec2::new(20.0, 12.0), 0.75),
    ] {
        let camera = ViewportCamera2D::new(
            PanelSize::new(240.0, 180.0).unwrap(),
            WorldPoint(center),
            zoom,
        )
        .unwrap();
        let pick_at = |world: Vec2, active_policy: Pick2dPolicy| {
            let cursor = camera.world_to_panel(WorldPoint(world)).unwrap();
            camera.pick_with_policy(cursor, &entries, active_policy)
        };

        // At center (16, 16): locked_id skipped; clipped_id clip mask covers [12, 20] x [12, 20] -> hits clipped_id!
        assert_eq!(pick_at(Vec2::new(16.0, 16.0), policy), Some(clipped_id));
        // With skip_locked = false, locked_id wins at (16, 16).
        assert_eq!(
            pick_at(Vec2::new(16.0, 16.0), policy.with_skip_locked(false)),
            Some(locked_id)
        );
        // At (2, 2): outside clip mask, on donut's opaque border -> hits donut_id!
        assert_eq!(pick_at(Vec2::new(2.0, 2.0), policy), Some(donut_id));
        // At (10, 10): outside clip mask [12, 20], inside donut transparent hole [8, 24],
        // on upper_map occupied cell (0, 0) -> passes through donut to hit upper_map_id!
        assert_eq!(pick_at(Vec2::new(10.0, 10.0), policy), Some(upper_map_id));
        // At (22, 10): outside clip mask [12, 20], inside donut transparent hole [8, 24],
        // on upper_map empty cell (1, 0) -> passes through donut AND empty tile to hit sprite_id!
        assert_eq!(pick_at(Vec2::new(22.0, 10.0), policy), Some(sprite_id));
        // Disabling alpha cutoff lets donut catch its transparent hole at (22, 10).
        assert_eq!(
            pick_at(Vec2::new(22.0, 10.0), policy.with_alpha_threshold(None)),
            Some(donut_id)
        );
        // Disabling respect_masks lets clipped_id catch (22, 10).
        assert_eq!(
            pick_at(Vec2::new(22.0, 10.0), policy.with_respect_masks(false)),
            Some(clipped_id)
        );
    }

    // Swap sprite layer above upper_map, then lower_map above both, and verify winner flips.
    doc.entities
        .retain(|row| [lower_map_id, sprite_id, upper_map_id].contains(&row.id));
    doc.entities
        .iter_mut()
        .find(|row| row.id == sprite_id)
        .unwrap()
        .set(&SpriteSource {
            size: Vec2::splat(32.0),
            layer: 6,
            ..SpriteSource::default()
        })
        .unwrap();
    scene.install_document(&doc, Some(&assets)).unwrap();
    scene.collect_pick_entries(|_| false, &mut entries);
    let camera = ViewportCamera2D::new(
        PanelSize::new(240.0, 180.0).unwrap(),
        WorldPoint(Vec2::splat(16.0)),
        2.0,
    )
    .unwrap();
    let occupied = camera
        .world_to_panel(WorldPoint(Vec2::new(8.0, 8.0)))
        .unwrap();
    assert_eq!(
        camera.pick_with_policy(occupied, &entries, policy),
        Some(sprite_id)
    );

    doc.entities
        .iter_mut()
        .find(|row| row.id == lower_map_id)
        .unwrap()
        .set(&TilemapSource {
            tileset: asset_id(200),
            tile_size: Vec2::splat(16.0),
            width: 2,
            height: 2,
            origin_x: 0,
            origin_y: 0,
            layer: 10,
            cells: PackedU16(vec![1, 1, 1, 1]),
        })
        .unwrap();
    scene.install_document(&doc, Some(&assets)).unwrap();
    scene.collect_pick_entries(|_| false, &mut entries);
    assert_eq!(
        camera.pick_with_policy(occupied, &entries, policy),
        Some(lower_map_id)
    );
}

#[test]
fn shared_png_refresh_survives_failed_tileset_in_either_id_order() {
    use nara_reflect::PackedU16;
    for ids in [
        [asset_id(411), asset_id(412)],
        [asset_id(412), asset_id(411)],
    ] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let image = asset_id(410);
        write_image(root, "assets/shared.png", image, PNG);
        let mut rows = Vec::new();
        for (i, id) in ids.into_iter().enumerate() {
            let path = format!("assets/{i}.tileset.ron");
            fs::write(root.join(&path),format!(r#"TileSet(image: "{image}", layout: (tile_size: (1.0,1.0),columns:1,rows:1), tiles:[()])"#)).unwrap();
            write_sidecar(root, &path, id, nara_asset::TILESET_IMPORTER);
            let mut row = SceneEntity::new(
                if i == 0 {
                    entity_id(411)
                } else {
                    entity_id(412)
                },
                "map",
            );
            row.set(&TilemapSource {
                tileset: id,
                tile_size: Vec2::ONE,
                width: 1,
                height: 1,
                origin_x: 0,
                origin_y: 0,
                layer: 0,
                cells: PackedU16(vec![1]),
            })
            .unwrap();
            rows.push(row);
        }
        let source = DirAssetSource::new(root).unwrap();
        let db = scan(root);
        let doc = document(rows);
        let mut old = PreviewAssets::load(&doc, &source, &db, &PreviewAssets::default()).unwrap();
        let fresh = old.image_hash(image).unwrap();
        let bytes = crate::assets::encode_test_ktx2(
            nara_asset::image::ImageExtent::new(1, 1),
            43,
            &[&[1, 2, 3, 255]],
        );
        old.images.insert(
            image,
            crate::assets::decode_thumbnail_image("old.ktx2", &bytes).unwrap(),
        );
        assert_ne!(old.image_hash(image), Some(fresh));
        fs::write(root.join("assets/0.tileset.ron"), "invalid").unwrap();
        let next = PreviewAssets::load(&doc, &source, &db, &old).unwrap();
        assert_eq!(next.image_hash(image), Some(fresh));
        assert!(ids.iter().all(|id| next.tileset(*id).is_some()));
    }
}

#[test]
fn invalid_tilemap_validation_does_not_poison_shared_tileset_or_remain_pickable() {
    use crate::assets::encode_test_ktx2;
    use nara_asset::image::ImageExtent;
    use nara_editor_viewport::viewport::{Pick2dPolicy, PickEntry2D};
    use nara_reflect::PackedU16;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let atlas_id = asset_id(410);
    let tileset_id = asset_id(411);

    let atlas_rgba = [120u8, 200, 140, 255].repeat(32 * 16);
    let atlas_ktx2 = encode_test_ktx2(ImageExtent::new(32, 16), 43, &[&atlas_rgba]);
    write_image(root, "assets/shared-atlas.ktx2", atlas_id, &atlas_ktx2);

    fs::create_dir_all(root.join("assets/sets")).unwrap();
    fs::write(
        root.join("assets/sets/shared.tileset.ron"),
        format!(
            r#"TileSet(
    image: "{atlas_id}",
    layout: (tile_size: (16.0, 16.0), columns: 2, rows: 1),
    sampler: (min_filter: nearest, mag_filter: nearest, mipmap_filter: nearest, address_mode_u: clamp_to_edge, address_mode_v: clamp_to_edge),
    tiles: [(), ()],
)"#
        ),
    )
    .unwrap();
    write_sidecar(
        root,
        "assets/sets/shared.tileset.ron",
        tileset_id,
        nara_asset::TILESET_IMPORTER,
    );

    let map_a_id = entity_id(411);
    let map_b_id = entity_id(412);
    let make_map = |id: EntityUuid, name: &str, layer: i32, cells: Vec<u16>| {
        let mut row = SceneEntity::new(id, name);
        row.set(&Transform::IDENTITY).unwrap();
        row.set(&TilemapSource {
            tileset: tileset_id,
            tile_size: Vec2::splat(16.0),
            width: 2,
            height: 1,
            origin_x: 0,
            origin_y: 0,
            layer,
            cells: PackedU16(cells),
        })
        .unwrap();
        row
    };

    let source = DirAssetSource::new(root).unwrap();
    let db = scan(root);
    let camera = ViewportCamera2D::new(
        PanelSize::new(200.0, 120.0).unwrap(),
        WorldPoint(Vec2::new(16.0, 8.0)),
        2.0,
    )
    .unwrap();
    let cursor = camera
        .world_to_panel(WorldPoint(Vec2::new(8.0, 8.0)))
        .unwrap();
    let policy = Pick2dPolicy::default();

    // Test both entity orderings ([Valid, Invalid] and [Invalid, Valid]):
    // Map B (layer 5, out-of-range tile ID 99) must NEVER evict the shared tileset
    // or intercept 2D picks above valid Map A (layer 0).
    for entities in [
        vec![
            make_map(map_a_id, "MapA", 0, vec![1, 2]),
            make_map(map_b_id, "MapB", 5, vec![1, 99]),
        ],
        vec![
            make_map(map_b_id, "MapB", 5, vec![1, 99]),
            make_map(map_a_id, "MapA", 0, vec![1, 2]),
        ],
    ] {
        let doc = document(entities);
        let assets = PreviewAssets::load(&doc, &source, &db, &PreviewAssets::default()).unwrap();
        assert!(assets.errors.is_empty(), "{:?}", assets.errors);
        assert!(assets.tilesets.contains_key(&tileset_id));
        assert!(assets.tilemap_errors.contains_key(&map_b_id));
        assert!(!assets.tilemap_errors.contains_key(&map_a_id));
        assert!(
            assets
                .diagnostics()
                .any(|err| matches!(err, PreviewError::Tilemap(msg) if msg.contains("MapB")))
        );

        let mut scene = PreviewScene::new().unwrap();
        scene.install_document(&doc, Some(&assets)).unwrap();
        assert!(
            scene
                .world()
                .get::<Tilemap>(scene.entities[&map_a_id])
                .is_some(),
            "Map A must stay rendered when Map B fails validation"
        );
        assert!(
            scene
                .world()
                .get::<Tilemap>(scene.entities[&map_b_id])
                .is_none(),
            "Map B must not install a rendered Tilemap when out-of-range"
        );

        let mut entries: Vec<PickEntry2D> = Vec::new();
        scene.collect_pick_entries(|_| false, &mut entries);
        assert_eq!(
            entries.iter().map(PickEntry2D::entity).collect::<Vec<_>>(),
            vec![map_a_id]
        );
        assert_eq!(
            camera.pick_with_policy(cursor, &entries, policy),
            Some(map_a_id)
        );
    }

    // Incremental edit path: starting with both valid, mutating Map B to an out-of-range
    // cell removes Map B's Tilemap and excludes it from 2D picks without rebuilding Map A.
    let mut doc = document(vec![
        make_map(map_a_id, "MapA", 0, vec![1, 2]),
        make_map(map_b_id, "MapB", 5, vec![1, 2]),
    ]);
    let valid_assets = PreviewAssets::load(&doc, &source, &db, &PreviewAssets::default()).unwrap();
    let mut scene = PreviewScene::new().unwrap();
    scene.install_document(&doc, Some(&valid_assets)).unwrap();
    let mut entries: Vec<PickEntry2D> = Vec::new();
    scene.collect_pick_entries(|_| false, &mut entries);
    assert_eq!(
        camera.pick_with_policy(cursor, &entries, policy),
        Some(map_b_id)
    );

    let rebuilds_before = scene.full_rebuilds;
    doc.entities[1] = make_map(map_b_id, "MapB", 5, vec![1, 99]);
    let degraded_assets = PreviewAssets::load(&doc, &source, &db, &valid_assets).unwrap();
    assert!(degraded_assets.tilesets.contains_key(&tileset_id));
    scene
        .install_changes(
            &doc,
            &degraded_assets,
            &SceneChangeSet {
                updated: vec![map_b_id],
                ..SceneChangeSet::default()
            },
        )
        .unwrap();
    assert_eq!(scene.full_rebuilds, rebuilds_before);
    assert!(
        scene
            .world()
            .get::<Tilemap>(scene.entities[&map_a_id])
            .is_some()
    );
    assert!(
        scene
            .world()
            .get::<Tilemap>(scene.entities[&map_b_id])
            .is_none()
    );
    scene.collect_pick_entries(|_| false, &mut entries);
    assert_eq!(
        entries.iter().map(PickEntry2D::entity).collect::<Vec<_>>(),
        vec![map_a_id]
    );
    assert_eq!(
        camera.pick_with_policy(cursor, &entries, policy),
        Some(map_a_id)
    );
}

#[test]
fn tilemap_pick_occupancy_reuses_arc_across_camera_redraws_and_updates_on_edit() {
    use nara_asset::{
        image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat, SamplerDescriptor},
        tilemap::{TileAtlasLayout, TileDefinition, TileSetAsset},
    };
    use nara_reflect::PackedU16;

    let image_id = asset_id(420);
    let tileset_id = asset_id(421);
    let map_id = entity_id(421);
    let sprite_id = entity_id(422);

    let rgba = ImageAsset::new(
        ImageExtent::new(2, 2),
        ImageFormat::Rgba8,
        ImageColorSpace::Srgb,
        vec![255u8; 2 * 2 * 4],
    )
    .unwrap();
    let mut assets = PreviewAssets::default();
    assets.images.insert(image_id, rgba);
    assets.tilesets.insert(
        tileset_id,
        TileSetAsset {
            animations: Vec::new(),
            image: image_id,
            layout: TileAtlasLayout::new(Vec2::splat(16.0), 1, 1).unwrap(),
            sampler: SamplerDescriptor::NEAREST_CLAMP,
            tiles: vec![TileDefinition::default()],
            terrains: Vec::new(),
            rules: Vec::new(),
        },
    );

    let mut map_row = SceneEntity::new(map_id, "LargeMap");
    map_row.set(&Transform::IDENTITY).unwrap();
    map_row
        .set(&TilemapSource {
            tileset: tileset_id,
            tile_size: Vec2::splat(16.0),
            width: 16,
            height: 16,
            origin_x: 0,
            origin_y: 0,
            layer: 0,
            cells: PackedU16(vec![1; 16 * 16]),
        })
        .unwrap();
    let sprite_row = sprite_entity(sprite_id, 1, Some(image_id));

    let mut doc = document(vec![map_row, sprite_row]);
    let mut scene = PreviewScene::new().unwrap();
    scene.install_document(&doc, Some(&assets)).unwrap();
    assert!(
        scene
            .image_alpha_by_handle
            .contains_key(&scene.images[&image_id].handle)
    );

    let extent = Extent2d::new(320, 240).unwrap();
    let cam_a = ViewportCamera2D::new(
        PanelSize::new(320.0, 240.0).unwrap(),
        WorldPoint(Vec2::ZERO),
        1.0,
    )
    .unwrap();
    let cam_b = ViewportCamera2D::new(
        PanelSize::new(320.0, 240.0).unwrap(),
        WorldPoint(Vec2::new(64.0, -32.0)),
        2.0,
    )
    .unwrap();

    scene.render_input(cam_a, extent).unwrap();
    let rev_a = scene.pick_revision();
    let mut entries = Vec::new();
    scene.collect_pick_entries(|_| false, &mut entries);
    let cells_a = entries
        .iter()
        .find(|e| e.entity() == map_id)
        .unwrap()
        .tile_grid
        .as_ref()
        .unwrap()
        .cells
        .clone();
    let alpha_a = entries
        .iter()
        .find(|e| e.entity() == sprite_id)
        .unwrap()
        .alpha_mask
        .as_ref()
        .unwrap()
        .rgba8
        .clone();

    // Camera-only redraw keeps pick_revision unchanged and clones cached Arc handles in O(1).
    scene.render_input(cam_b, extent).unwrap();
    assert_eq!(scene.pick_revision(), rev_a);
    scene.collect_pick_entries(|_| false, &mut entries);
    let cells_b = entries
        .iter()
        .find(|e| e.entity() == map_id)
        .unwrap()
        .tile_grid
        .as_ref()
        .unwrap()
        .cells
        .clone();
    let alpha_b = entries
        .iter()
        .find(|e| e.entity() == sprite_id)
        .unwrap()
        .alpha_mask
        .as_ref()
        .unwrap()
        .rgba8
        .clone();
    assert!(Arc::ptr_eq(&cells_a, &cells_b));
    assert!(Arc::ptr_eq(&alpha_a, &alpha_b));

    // Moving the map transform without editing cells still reuses the cached occupancy Arc.
    doc.entities[0]
        .set(&Transform::from_xy(32.0, 16.0))
        .unwrap();
    scene
        .install_changes(
            &doc,
            &assets,
            &SceneChangeSet {
                updated: vec![map_id],
                ..SceneChangeSet::default()
            },
        )
        .unwrap();
    assert_ne!(scene.pick_revision(), rev_a);
    scene.collect_pick_entries(|_| false, &mut entries);
    let cells_moved = entries
        .iter()
        .find(|e| e.entity() == map_id)
        .unwrap()
        .tile_grid
        .as_ref()
        .unwrap()
        .cells
        .clone();
    assert!(Arc::ptr_eq(&cells_a, &cells_moved));

    // Editing a cell allocates a fresh occupancy Arc reflecting the updated cell.
    let mut edited = doc.entities[0].typed::<TilemapSource>().unwrap().unwrap();
    edited.cells.0[0] = 0;
    doc.entities[0].set(&edited).unwrap();
    scene
        .install_changes(
            &doc,
            &assets,
            &SceneChangeSet {
                updated: vec![map_id],
                ..SceneChangeSet::default()
            },
        )
        .unwrap();
    scene.collect_pick_entries(|_| false, &mut entries);
    let cells_edited = entries
        .iter()
        .find(|e| e.entity() == map_id)
        .unwrap()
        .tile_grid
        .as_ref()
        .unwrap()
        .cells
        .clone();
    assert!(!Arc::ptr_eq(&cells_a, &cells_edited));
    assert_eq!(cells_edited[0], 0);
}

#[test]
fn lut_only_images_reload_recover_and_retire_for_each_slot() {
    use nara_render_data::{AtmosphereSettings, ColorGradingLut, ColorGradingSettings};
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let source = DirAssetSource::new(root).unwrap();
    fs::create_dir(root.join("assets")).unwrap();
    let ids = [800, 801, 802].map(asset_id);
    let products = ids.map(nara_asset::AssetProductRef::primary);
    let [volume, primary, secondary] =
        products.map(|product| Some(ColorGradingLut::try_from_image(2, product).unwrap()));
    let mut row = SceneEntity::new(entity_id(810), "LUTs");
    row.set(&AtmosphereSettings {
        lut: volume,
        ..Default::default()
    })
    .unwrap();
    row.set(&ColorGradingSettings {
        lut: primary,
        secondary_lut: secondary,
        ..Default::default()
    })
    .unwrap();
    let doc = document(vec![row]);
    let load = |previous: &PreviewAssets| {
        PreviewAssets::load(&doc, &source, &scan(root), previous).unwrap()
    };
    let missing = load(&PreviewAssets::default());
    assert_eq!(missing.diagnostics().count(), 3);
    for id in ids {
        let path = format!("assets/{id}.png");
        write_image(root, &path, id, PNG);
        write_sidecar(root, &path, id, "nara.raw");
    }
    let wrong = load(&missing);
    assert_eq!(wrong.diagnostics().count(), 3);
    assert!(wrong.surfaces.images.is_empty());
    for id in ids {
        write_image(root, &format!("assets/{id}.png"), id, PNG);
    }
    let valid = load(&wrong);
    assert_eq!(valid.diagnostics().count(), 0);
    assert_eq!(valid.surfaces.images.len(), 3);
    for id in ids {
        fs::write(root.join(format!("assets/{id}.png")), b"broken").unwrap();
    }
    let corrupt = load(&valid);
    assert_eq!(corrupt.diagnostics().count(), 3);
    for product in products {
        assert!(corrupt.surfaces.unchanged(&valid.surfaces, &product));
        assert!(corrupt.surfaces.images.contains_key(&product));
    }
    for id in ids {
        write_image(root, &format!("assets/{id}.png"), id, PNG);
    }
    let recovered = load(&corrupt);
    assert_eq!(recovered.diagnostics().count(), 0);
    assert!(valid.surfaces.same_content(&recovered.surfaces));
    for id in ids {
        for suffix in ["png", "png.meta"] {
            fs::remove_file(root.join(format!("assets/{id}.{suffix}"))).unwrap();
        }
    }
    let deleted = load(&recovered);
    assert_eq!(deleted.diagnostics().count(), 3);
    assert!(deleted.surfaces.images.is_empty());
}

#[test]
fn shared_sprite_and_sky_png_policy_is_independent_of_entity_ids() {
    use nara_scene::components::SkyboxSource;
    let dir = tempfile::tempdir().unwrap();
    let image = asset_id(37);
    write_image(dir.path(), "assets/shared.png", image, PNG);
    let db = scan(dir.path());
    let source = DirAssetSource::new(dir.path()).unwrap();
    let make = |sprite, sky| {
        let mut row = SceneEntity::new(entity_id(sky), "Sky");
        row.set(&SkyboxSource {
            image: Some(nara_asset::AssetProductRef::primary(image)),
            ..Default::default()
        })
        .unwrap();
        let mut rows = vec![sprite_entity(entity_id(sprite), 0, Some(image)), row];
        rows.sort_by_key(|row| row.id);
        document(rows)
    };
    let docs = [make(1, 2), make(2, 1)];
    let previous = PreviewAssets::load(&docs[0], &source, &db, &PreviewAssets::default()).unwrap();
    let reversed = PreviewAssets::load(&docs[1], &source, &db, &previous).unwrap();
    assert_eq!(previous.image_hash(image), reversed.image_hash(image));
    assert!(reversed.errors.is_empty());
    fs::write(dir.path().join("assets/shared.png"), b"broken").unwrap();
    for doc in docs {
        for cache in [&previous, &PreviewAssets::default()] {
            assert!(
                matches!(PreviewAssets::load(&doc, &source, &db, cache), Err(PreviewError::DecodeImage(details)) if details.path == "assets/shared.png")
            );
        }
    }
}
