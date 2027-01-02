use super::*;

#[test]
fn animation_assets_follow_scene_dependencies_and_revalidate_warm_cooks() {
    use nara_scene::{
        authoring::SceneEntity,
        components::{AnimationSource, SpriteAnimatorSource},
    };

    let folder = tempfile::tempdir().unwrap();
    let project = folder.path();
    fixture(project);
    let catalog = ComponentSchemaCatalog::from_components(
        nara_scene::authoring::builtin_component_schemas().unwrap(),
    )
    .unwrap();
    finish_refresh(
        project,
        ExitStatus::from_raw(0),
        catalog.to_json_string().unwrap().as_bytes(),
        || false,
    )
    .unwrap();
    let root = project.join("assets");
    let frames: AssetId = "0193a100-1111-7000-8000-000000000023".parse().unwrap();
    let tracks: AssetId = "0193a100-1111-7000-8000-000000000024".parse().unwrap();
    for (name, id, importer, source) in [
        (
            "actor.flipbook.ron",
            frames,
            "nara.sprite-animation",
            r#"(clips: [(name: "idle", mode: Once, frames: [(min: (0.0, 0.0), size: (1.0, 1.0), duration_ns: 100000000)])])"#,
        ),
        (
            "actor.anim.ron",
            tracks,
            "nara.property-animation",
            r#"(duration_ns: 100000000, tracks: [(component: "nara.Transform", path: "rotation_z", keyframes: [(time_ns: 0, value: F32(0.0)), (time_ns: 100000000, value: F32(1.0))])])"#,
        ),
    ] {
        fs::write(root.join(name), source).unwrap();
        fs::write(
            root.join(format!("{name}.meta")),
            format!(r#"AssetMeta(id: "{id}", importer: "{importer}", settings: ())"#),
        )
        .unwrap();
    }
    let actor = ENTRY.parse().unwrap();
    let mut row = SceneEntity::new(actor, "Animated actor");
    row.set(&SpriteAnimatorSource {
        set: frames,
        clip: "idle".into(),
    })
    .unwrap();
    row.set(&AnimationSource { clip: tracks }).unwrap();
    let mut scene = SceneDocument::new(ENTRY.parse().unwrap());
    scene.entities.push(row);
    let scene_path = root.join("entry.scene.ron");
    scene.write(&scene_path).unwrap();

    let cook = || cook_project(project, ProjectTrust::Untrusted, || false, |_| {});
    let first = cook().unwrap();
    assert_eq!((first.assets, first.cache_misses), (3, 3));
    let bytes = fs::read(&first.archive).unwrap();
    let archive = NpakArchive::from_bytes(bytes.clone()).unwrap();
    assert_eq!(
        &archive
            .read_kind(frames, NpakEntryKind::SpriteAnimation)
            .unwrap()[..4],
        b"NSAN"
    );
    assert_eq!(
        &archive
            .read_kind(tracks, NpakEntryKind::PropertyAnimation)
            .unwrap()[..4],
        b"NPAN"
    );
    let second = cook().unwrap();
    assert_eq!((second.cache_hits, second.cache_misses), (3, 0));
    assert_eq!(fs::read(&second.archive).unwrap(), bytes);

    let assert_rejected = |diagnostic: &str| {
        let Err(DeliveryError::Asset { id, message, .. }) = cook() else {
            panic!("expected a scene asset diagnostic for {diagnostic}");
        };
        assert_eq!(id, ENTRY.parse().unwrap());
        assert!(message.contains(&actor.to_string()), "{message}");
        assert!(message.contains(&frames.to_string()), "{message}");
        assert!(message.contains(diagnostic), "{message}");
        assert_eq!(fs::read(&second.archive).unwrap(), bytes);
    };
    scene.entities[0]
        .set(&SpriteAnimatorSource {
            set: frames,
            clip: String::new(),
        })
        .unwrap();
    scene.write(&scene_path).unwrap();
    assert_rejected(r#"empty clip ("")"#);

    // Restore the cached scene and change only the referenced animation set.
    scene.entities[0]
        .set(&SpriteAnimatorSource {
            set: frames,
            clip: "idle".into(),
        })
        .unwrap();
    scene.write(&scene_path).unwrap();
    let frames_path = root.join("actor.flipbook.ron");
    let frames_source = fs::read_to_string(&frames_path).unwrap();
    fs::write(&frames_path, frames_source.replace("\"idle\"", "\"run\"")).unwrap();
    assert_rejected(r#"unknown clip "idle""#);
}

#[test]
fn tilemap_cook_links_and_caches_the_atlas_and_rejects_missing_tiles() {
    use nara_asset::tilemap::TileSetAsset;
    use nara_core::Vec2;
    use nara_scene::authoring::{SceneEntity, TilemapSource};

    let folder = tempfile::tempdir().unwrap();
    let project = folder.path();
    fixture(project);
    let catalog = ComponentSchemaCatalog::from_components(
        nara_scene::authoring::builtin_component_schemas().unwrap(),
    )
    .unwrap();
    finish_refresh(
        project,
        ExitStatus::from_raw(0),
        catalog.to_json_string().unwrap().as_bytes(),
        || false,
    )
    .unwrap();
    let root = project.join("assets");
    let scene_path = root.join("entry.scene.ron");
    let id = "0193a100-1111-7000-8000-000000000022";
    let mut source = TilemapSource {
        projection: Default::default(),
        tileset: nara_asset::AssetProductRef::primary(id.parse().unwrap()),
        tile_size: Vec2::splat(2.0),
        width: 2,
        height: 1,
        origin_x: -1,
        origin_y: 0,
        layer: -2,
        cells: vec![0, 1].into(),
    };
    let mut document = SceneDocument::new(ENTRY.parse().unwrap());
    let mut map = SceneEntity::new(ENTRY.parse().unwrap(), "Tiles");
    map.set(&source).unwrap();
    document.entities.push(map);
    document.write(&scene_path).unwrap();
    fs::write(root.join("walls.tileset.ron"), format!(r#"TileSet(image: "{PNG}", layout: (tile_size: (1.0, 1.0), columns: 1, rows: 1), tiles: [(solid: true)])"#)).unwrap();
    fs::write(
        root.join("walls.tileset.ron.meta"),
        format!(r#"AssetMeta(id: "{id}", importer: "nara.tileset", settings: ())"#),
    )
    .unwrap();

    let cook = || cook_project(project, ProjectTrust::Untrusted, || false, |_| {});
    let first = cook().unwrap();
    assert_eq!((first.assets, first.cache_misses), (3, 3));
    let bytes = fs::read(&first.archive).unwrap();
    let archive = NpakArchive::from_bytes(bytes.clone()).unwrap();
    let tileset = archive
        .read_product_kind(source.tileset, NpakEntryKind::TileSet)
        .unwrap();
    assert_eq!(&tileset[..4], b"NTLS");
    assert_eq!(
        TileSetAsset::from_cooked(&tileset).unwrap().image,
        PNG.parse().unwrap()
    );
    assert!(
        archive
            .read_kind(PNG.parse().unwrap(), NpakEntryKind::Image)
            .is_ok()
    );
    let repeat = cook().unwrap();
    assert_eq!((repeat.cache_hits, repeat.cache_misses), (3, 0));
    assert_eq!(fs::read(&repeat.archive).unwrap(), bytes);

    source.cells.0[1] = 2;
    document.entities[0].set(&source).unwrap();
    document.write(&scene_path).unwrap();
    assert!(
        matches!(cook(), Err(DeliveryError::Asset { message, .. }) if message.contains("selects tile 2"))
    );
    assert_eq!(fs::read(&repeat.archive).unwrap(), bytes);
}

#[test]
fn export_includes_indexed_flipbooks_without_admitting_new_sources() {
    let folder = tempfile::tempdir().unwrap();
    let root = folder.path();
    let assets = root.join("assets");
    fs::create_dir(&assets).unwrap();
    fs::write(
        root.join("nara.toml"),
        "[project]\nname='Sprites'\nversion='0.1.0'\n[delivery]\n",
    )
    .unwrap();
    let source = r#"(clips: [(name: "idle", mode: PingPong, frames: [(min: (0.0, 0.0), size: (1.0, 1.0), duration_ns: 2)])])"#;
    fs::write(assets.join("old.flipbook.ron"), source).unwrap();
    let sidecar = format!(
        r#"AssetMeta(id: "{ENTRY}", importer: "{}", settings: ())"#,
        nara_asset::SPRITE_ANIMATION_IMPORTER
    );
    fs::write(assets.join("old.flipbook.ron.meta"), &sidecar).unwrap();
    fs::write(assets.join("new.flipbook.ron"), source).unwrap();
    let (report, _) = cook_with_policy(
        root,
        CookPolicy {
            discover_sources: false,
            schema_publication: SchemaPublication::Delivery,
            ..ProjectTrust::Untrusted.into()
        },
        default_importers().unwrap().into(),
        || false,
        |_| {},
    )
    .unwrap();
    assert_eq!(report.assets, 1);
    let archive = NpakArchive::open(report.archive).unwrap();
    let bytes = archive
        .read_kind(ENTRY.parse().unwrap(), NpakEntryKind::SpriteAnimation)
        .unwrap();
    assert!(
        nara_sprite_anim::SpriteAnimationSet::from_cooked(&bytes)
            .unwrap()
            .get("idle")
            .is_some()
    );
    assert_eq!(
        fs::read_to_string(assets.join("old.flipbook.ron.meta")).unwrap(),
        sidecar
    );
    assert!(!assets.join("new.flipbook.ron.meta").exists());
}
