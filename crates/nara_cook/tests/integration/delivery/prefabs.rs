use super::*;

#[cfg(feature = "schema-3d")]
#[test]
fn temporal_upscaler_prefab_cooks_into_a_typed_scene_without_schema_cache() {
    use nara_render_data_3d::{RenderScalePolicy, TemporalUpscaler, UpscalerPreference};
    use nara_scene::cooked::CookedRegistry;
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path();
    fixture(project);
    let path = project.join("assets/node.prefab.ron");
    let prefab = r#"
Prefab(version: 1, id: "0513a100-1111-7000-8000-000000000003",
    entities: [(id: "0513a100-1111-7000-8000-000000000004", name: "Camera",
        components: {"nara.TemporalUpscaler": (scale: {"Fixed": 0.75}, backend: {"External": 42})})])"#;
    fs::write(&path, prefab).unwrap();
    let cook = || cook_project(project, ProjectTrust::Untrusted, || false, |_| {});
    let report = cook().unwrap();
    let archive = NpakArchive::open(&report.archive).unwrap();
    let bytes = archive
        .read_kind(ENTRY.parse().unwrap(), NpakEntryKind::Scene)
        .unwrap();
    let mut registry = CookedRegistry::new();
    registry
        .register_builtins()
        .unwrap()
        .register::<TemporalUpscaler>()
        .unwrap();
    let mut world = nara_ecs::World::new();
    CookedScene::parse(&bytes)
        .unwrap()
        .instantiate(&mut world, &registry)
        .unwrap();
    assert_eq!(
        *world.query::<&TemporalUpscaler>().single(&world).unwrap(),
        TemporalUpscaler {
            scale: RenderScalePolicy::Fixed(0.75),
            backend: UpscalerPreference::External(42),
            ..Default::default()
        }
    );
    fs::write(&path, prefab.replace("0.75", "0.125")).unwrap();
    assert!(cook().is_err());
}

#[test]
fn cook_and_inspect_resolve_render_layers_in_scenes_and_nested_prefabs_without_schema_cache() {
    use nara_core::Vec3;
    use nara_render_data::RenderLayers;
    use nara_scene::{
        cooked::CookedRegistry,
        spatial::{OriginExempt, RenderOrder2d, Transform},
    };

    const INNER: &str = "0193a100-1111-7000-8000-000000000007";
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path();
    let assets = project.join("assets");
    fs::create_dir(&assets).unwrap();
    fs::write(
        project.join("nara.toml"),
        format!(
            "[project]\nname = 'Layers'\nversion = '0.1.0'\n[delivery]\nscenes = ['{ENTRY}']\n"
        ),
    )
    .unwrap();
    for (filename, id, importer, source) in [
        (
            "entry.scene.ron",
            ENTRY,
            "nara.scene",
            format!(
                r#"
Scene(version: 1, id: "0513a100-1111-7000-8000-000000000001",
    assets: {{"outer": (id: "{PREFAB}", hint: "outer.prefab.ron")}},
    entities: [
        (id: "0513a100-1111-7000-8000-000000000002", name: "Scene layers",
            components: {{"nara.RenderLayers": 4}}),
        (id: "0513a100-1111-7000-8000-000000000003", name: "Mount", prefab: "@outer",
            overrides: {{"nara.Transform.translation": (2.0, 3.0, 4.0), "nara.RenderOrder2d.sub_order": 2.5}}),
    ])"#
            ),
        ),
        (
            "outer.prefab.ron",
            PREFAB,
            "nara.prefab",
            format!(
                r#"
Prefab(version: 1, id: "0513a100-1111-7000-8000-000000000004",
    assets: {{"inner": (id: "{INNER}", hint: "inner.prefab.ron")}},
    entities: [(id: "0513a100-1111-7000-8000-000000000005", name: "Inner mount", prefab: "@inner")])"#
            ),
        ),
        (
            "inner.prefab.ron",
            INNER,
            "nara.prefab",
            r#"
Prefab(version: 1, id: "0513a100-1111-7000-8000-000000000006",
    entities: [(id: "0513a100-1111-7000-8000-000000000007", name: "Prefab layers",
        components: {"nara.RenderLayers": 32, "nara.Transform": (),
            "nara.RenderOrder2d": (sub_order: 1.25), "nara.OriginExempt": ()})])"#
                .into(),
        ),
    ] {
        fs::write(assets.join(filename), source).unwrap();
        fs::write(
            assets.join(format!("{filename}.meta")),
            format!(r#"AssetMeta(id: "{id}", importer: "{importer}", settings: ())"#),
        )
        .unwrap();
    }
    assert!(!project.join(SCHEMA_CACHE_PATH).exists());

    let report = cook_project(project, ProjectTrust::Untrusted, || false, |_| {}).unwrap();
    let archive = NpakArchive::open(&report.archive).unwrap();
    let bytes = archive
        .read_kind(ENTRY.parse().unwrap(), NpakEntryKind::Scene)
        .unwrap();
    let mut registry = CookedRegistry::new();
    registry
        .register_builtins()
        .unwrap()
        .register::<RenderLayers>()
        .unwrap();
    let mut world = nara_ecs::World::new();
    CookedScene::parse(&bytes)
        .unwrap()
        .instantiate(&mut world, &registry)
        .unwrap();
    let mut masks: Vec<_> = world
        .query::<&RenderLayers>()
        .iter(&world)
        .map(|layers| layers.0.bits())
        .collect();
    masks.sort_unstable();
    assert_eq!(masks, [4, 32]);
    let (transform, order, _) = world
        .query::<(&Transform, &RenderOrder2d, &OriginExempt)>()
        .single(&world)
        .unwrap();
    assert_eq!(transform.translation, Vec3::new(2.0, 3.0, 4.0));
    assert_eq!(order.sub_order, 2.5);

    use nara_cook::source::{Inspection, inspection_catalog, load_prefab, read_scene_document};
    let index = Inspection::open(project).unwrap();
    let catalog = inspection_catalog(project, &mut Vec::new()).unwrap();
    let asset = index.resolve("entry.scene.ron").unwrap();
    let scene = read_scene_document(&index, asset, &catalog).unwrap();
    let expanded =
        nara_scene::authoring::prefab::expand_prefabs_for_editor(&scene, &catalog, |id| {
            load_prefab(&index, id, catalog.components())
        })
        .unwrap();
    let mut masks = expanded
        .document
        .entities
        .iter()
        .filter_map(|entity| {
            entity
                .typed::<RenderLayers>()
                .unwrap()
                .map(|layers| layers.0.bits())
        })
        .collect::<Vec<_>>();
    masks.sort_unstable();
    assert_eq!(masks, [4, 32]);
}

#[test]
fn packages_only_flattened_dependencies_and_caches_each_input_cut() {
    let temp = tempfile::tempdir().unwrap();
    fixture(temp.path());
    let builtins = nara_scene::authoring::builtin_component_schemas().unwrap();
    let catalog = ComponentSchemaCatalog::from_components(builtins).unwrap();
    fs::create_dir_all(ProjectWorkspaceLayout::new(temp.path()).schema_dir()).unwrap();
    fs::write(
        temp.path().join(SCHEMA_CACHE_PATH),
        catalog.to_json_string().unwrap(),
    )
    .unwrap();
    let cook = || {
        cook_project(
            temp.path(),
            ProjectTrust::Untrusted,
            || false,
            |_| {
                panic!("cached data cooking must not run a build");
            },
        )
        .unwrap()
    };
    let first = cook();
    assert_eq!(
        (first.assets, first.cache_hits, first.cache_misses),
        (4, 0, 4)
    );
    let first_bytes = fs::read(&first.archive).unwrap();
    let pack = NpakArchive::from_bytes(first_bytes.clone()).unwrap();
    assert_eq!(pack.entries().len(), 5);
    assert!(
        pack.entry_product(nara_scene::cooked::boot::BOOT_INDEX_PRODUCT)
            .is_some()
    );
    assert!(pack.entry(PREFAB.parse().unwrap()).is_none());
    assert!(pack.entry(UNUSED.parse().unwrap()).is_none());
    let bytes = pack
        .read_kind(ENTRY.parse().unwrap(), NpakEntryKind::Scene)
        .unwrap();
    let scene = CookedScene::parse(&bytes).unwrap();
    assert_eq!(scene.entity_count(), 1);
    assert_eq!(
        scene.asset_dependencies(),
        &[
            AssetProductRef::primary(PNG.parse().unwrap()),
            AssetProductRef::primary(MATERIAL.parse().unwrap())
        ]
    );
    let image = pack
        .read_kind(PNG.parse().unwrap(), NpakEntryKind::Image)
        .unwrap();
    assert_eq!(&image[..4], b"NIMG");
    let shader = pack
        .read_kind(SHADER.parse().unwrap(), NpakEntryKind::Shader2d)
        .unwrap();
    assert!(
        std::str::from_utf8(&shader)
            .unwrap()
            .contains("material_fragment")
    );
    let material = pack
        .read_kind(MATERIAL.parse().unwrap(), NpakEntryKind::Material2d)
        .unwrap();
    let binding = nara_render_2d::material::Material2dAsset::from_cooked(&material)
        .unwrap()
        .bind_cooked_shader(&shader)
        .unwrap();
    assert_eq!(binding.generation().shader().user_source(), VALID_SHADER);

    let again = cook();
    assert_eq!((again.cache_hits, again.cache_misses), (4, 0));
    assert_eq!(first_bytes, fs::read(&again.archive).unwrap());

    let root = temp.path().join("assets");
    fs::rename(root.join("pixel.png"), root.join("renamed.png")).unwrap();
    fs::rename(root.join("pixel.png.meta"), root.join("renamed.png.meta")).unwrap();
    fs::rename(root.join("effect.2d.wgsl"), root.join("renamed.2d.wgsl")).unwrap();
    fs::rename(
        root.join("effect.2d.wgsl.meta"),
        root.join("renamed.2d.wgsl.meta"),
    )
    .unwrap();
    let moved = cook();
    // The unified shader importer consults the path to select WGSL or WESL.
    assert_eq!((moved.cache_hits, moved.cache_misses), (3, 1));
    let moved_bytes = fs::read(&moved.archive).unwrap();
    assert_ne!(first_bytes, moved_bytes);
    let moved_pack = NpakArchive::from_bytes(moved_bytes.clone()).unwrap();
    let path = |name| nara_asset::AssetSourcePath::new(name).unwrap();
    assert_eq!(moved_pack.resolve_path(&path("pixel.png")), None);
    assert_eq!(
        moved_pack.resolve_path(&path("renamed.png")),
        Some(PNG.parse().unwrap())
    );
    assert_eq!(moved_pack.resolve_path(&path("effect.2d.wgsl")), None);
    assert_eq!(
        moved_pack.resolve_path(&path("renamed.2d.wgsl")),
        Some(SHADER.parse().unwrap())
    );
    let keys = |archive: &NpakArchive| {
        archive
            .entries()
            .iter()
            .map(|entry| entry.reference())
            .collect::<std::collections::BTreeSet<_>>()
    };
    assert_eq!(keys(&pack), keys(&moved_pack));
    for entry in pack.entries() {
        let key = entry.reference();
        let moved = moved_pack.entry_product(key).unwrap();
        assert_eq!(
            (entry.kind, entry.compression),
            (moved.kind, moved.compression)
        );
        assert_eq!(
            moved_pack.read_product(key).unwrap(),
            pack.read_product(key).unwrap()
        );
    }

    let prefab = root.join("node.prefab.ron");
    let edited = fs::read_to_string(&prefab)
        .unwrap()
        .replace("(12.0, 8.0)", "(14.0, 8.0)");
    fs::write(prefab, edited).unwrap();
    let edited = cook();
    assert_eq!((edited.cache_hits, edited.cache_misses), (3, 1));
    let edited_bytes = fs::read(&edited.archive).unwrap();
    assert_ne!(moved_bytes, edited_bytes);

    fs::write(root.join("renamed.2d.wgsl"), "invalid WGSL").unwrap();
    let error = cook_project(temp.path(), ProjectTrust::Untrusted, || false, |_| {}).unwrap_err();
    assert!(
        matches!(error.root_error(), DeliveryError::Asset { id, .. } if *id == SHADER.parse().unwrap())
    );
    assert_eq!(edited_bytes, fs::read(&edited.archive).unwrap());
}

#[test]
fn standalone_prefab_cooks_into_npak_and_loads_as_an_independent_instance() {
    use nara_app::App;
    use nara_asset::{
        AssetAppExt, AssetPlugin, Assets, RuntimeAssetSource, image::ImageAssetLoader,
        load_asset_sync,
    };
    use nara_core::{EntityUuid, Vec2};
    use nara_reflect::ComponentRegistryPlugin;
    use nara_render_2d::material::Material2dLoader;
    use nara_scene::{
        Name, PrefabAsset, PrefabInstantiateOptions, PrefabMember, PrefabOrigin, SceneManager,
        ScenePlugin, components::SpriteSource, cooked::CookedPrefab, instantiate_prefab_sync,
    };

    const STANDALONE: &str = "0193a100-1111-7000-8000-000000000007";
    let directory = tempfile::tempdir().unwrap();
    let project = directory.path();
    fixture(project);
    fs::write(project.join("nara.toml"), format!(
        "[project]\nname = 'Prefab fixture'\nversion = '0.1.0'\n[delivery]\nassets = ['{STANDALONE}']\n",
    )).unwrap();
    let root = project.join("assets");
    fs::write(
        root.join("standalone.prefab.ron"),
        format!(
            r#"
Prefab(version: 1, id: "0513a100-1111-7000-8000-000000000005",
    assets: {{"node": (id: "{PREFAB}", hint: "node.prefab.ron")}},
    entities: [
        (id: "0513a100-1111-7000-8000-000000000006", name: "Standalone", prefab: "@node"),
        (id: "0513a100-1111-7000-8000-000000000007", name: "Child",
         parent: Some("0513a100-1111-7000-8000-000000000006")),
    ])"#
        ),
    )
    .unwrap();
    fs::write(
        root.join("standalone.prefab.ron.meta"),
        format!(r#"AssetMeta(id: "{STANDALONE}", importer: "nara.prefab", settings: ())"#,),
    )
    .unwrap();
    let cook = || cook_project(project, ProjectTrust::Untrusted, || false, |_| {});
    let id: AssetId = STANDALONE.parse().unwrap();
    let root_uuid: EntityUuid = "0513a100-1111-7000-8000-000000000008".parse().unwrap();
    let first = cook().unwrap();
    assert_eq!(
        (first.assets, first.cache_hits, first.cache_misses),
        (4, 0, 4)
    );
    let bytes = fs::read(&first.archive).unwrap();
    let archive = NpakArchive::from_bytes(bytes.clone()).unwrap();
    assert!(archive.entry(ENTRY.parse().unwrap()).is_none());
    assert!(archive.entry(PREFAB.parse().unwrap()).is_none());
    assert_eq!(archive.entry(id).unwrap().kind.to_wire(), 20);
    let payload = archive.read_kind(id, NpakEntryKind::Prefab).unwrap();
    assert_eq!(&payload[..8], b"NPRF\x01\x00\x00\x00");
    let prefab = CookedPrefab::parse(&payload).unwrap();
    assert_eq!(prefab.entity_count(), 2);
    assert_eq!(
        prefab.asset_dependencies(),
        &[
            AssetProductRef::primary(PNG.parse().unwrap()),
            AssetProductRef::primary(MATERIAL.parse().unwrap()),
        ]
    );
    {
        let mut app = App::new();
        app.add_plugins((ComponentRegistryPlugin, AssetPlugin, ScenePlugin))
            .unwrap()
            .register_asset_loader(ImageAssetLoader)
            .unwrap()
            .register_asset_loader(Material2dLoader)
            .unwrap();
        app.set_asset_source(RuntimeAssetSource::from_npak(&first.archive).unwrap())
            .unwrap();
        let world = app.world_mut().unwrap();
        let handle = load_asset_sync::<PrefabAsset>(world, id).unwrap();
        let loaded = world.resource::<Assets<PrefabAsset>>().get(handle).unwrap();
        assert_eq!(loaded.bytes(), payload);
        let spawned = instantiate_prefab_sync(
            world,
            id,
            PrefabInstantiateOptions::default().with_instance_uuid(root_uuid),
        )
        .unwrap();
        assert_eq!(
            world.get::<Name>(spawned.root).unwrap().as_str(),
            "Standalone"
        );
        assert_eq!(
            world.get::<SpriteSource>(spawned.root).unwrap().size,
            Vec2::new(12.0, 8.0)
        );
        assert_eq!(
            world.get::<PrefabOrigin>(spawned.root),
            Some(&PrefabOrigin {
                prefab: id,
                instance_uuid: root_uuid
            })
        );
        assert_eq!(
            world.resource::<SceneManager>().entities(spawned.instance),
            Some(&spawned.entities)
        );
        let child = spawned
            .entities
            .iter()
            .find(|&(&uuid, _)| uuid != root_uuid)
            .unwrap()
            .1;
        assert_eq!(world.get::<PrefabMember>(*child).unwrap().root, root_uuid);
    }

    let warm = cook().unwrap();
    assert_eq!((warm.cache_hits, warm.cache_misses), (4, 0));
    assert_eq!(fs::read(&warm.archive).unwrap(), bytes);
    let nested_meta = root.join("node.prefab.ron.meta");
    let meta = fs::read_to_string(&nested_meta).unwrap();
    fs::write(
        &nested_meta,
        format!("{meta}\n// fingerprinted nested sidecar\n"),
    )
    .unwrap();
    let meta_edit = cook().unwrap();
    assert_eq!((meta_edit.cache_hits, meta_edit.cache_misses), (3, 1));
    assert_eq!(fs::read(&meta_edit.archive).unwrap(), bytes);

    let nested = root.join("node.prefab.ron");
    let source = fs::read_to_string(&nested)
        .unwrap()
        .replace("(12.0, 8.0)", "(14.0, 8.0)");
    fs::write(&nested, &source).unwrap();
    let edited = cook().unwrap();
    assert_eq!((edited.cache_hits, edited.cache_misses), (3, 1));
    let edited_bytes = fs::read(&edited.archive).unwrap();
    assert_ne!(edited_bytes, bytes);
    fs::write(
        &nested,
        source.replace(r#"image: "@pixel""#, r#"image: "@paint""#),
    )
    .unwrap();
    assert!(matches!(cook(), Err(DeliveryError::WrongProductKind {
        owner, reference, expected: NpakEntryKind::Image, actual: NpakEntryKind::Material2d,
    }) if owner == AssetProductRef::primary(id) && reference.source_id() == MATERIAL.parse().unwrap()));
    assert_eq!(fs::read(&edited.archive).unwrap(), edited_bytes);
}

#[test]
fn delivery_validates_auxiliary_prefab_slots_and_attributes_links_to_the_product() {
    use nara_asset::{ImportContext, ImportedBundle, ImportedProduct};
    use nara_core::{EntityUuid, Vec2};
    use nara_scene::{
        Name,
        authoring::{PrefabInstance, SceneEntity, TilemapSource},
        components::{SpriteAnimatorSource, SpriteSource},
        cook::cook_prefab,
    };

    #[derive(nara_ecs::Component, Schema)]
    #[schema(id = "test.Link", version = 1, transparent)]
    struct Target(EntityUuid);

    const SOURCE: &str = "0193a100-1111-7000-8000-000000000008";
    let directory = tempfile::tempdir().unwrap();
    let project = directory.path();
    fixture(project);
    fs::write(project.join("nara.toml"), format!(
        "[project]\nname = 'Auxiliary prefab fixture'\nversion = '0.1.0'\n[delivery]\nassets = ['{SOURCE}']\n",
    )).unwrap();
    let assets = project.join("assets");
    let source_file = assets.join("bundle.fixture");
    let meta = format!(r#"AssetMeta(id: "{SOURCE}", importer: "fixture.bundle", settings: ())"#);
    fs::write(assets.join("bundle.fixture.meta"), &meta).unwrap();
    let meta = nara_asset::AssetMeta::from_ron(&meta).unwrap();
    let owner = ImportContext::new(&meta, "test")
        .named_subproduct("prefab")
        .unwrap();
    let source_id = owner.source_id();
    let mut importers = default_importers().unwrap();
    importers
        .register_adapter("fixture.bundle", "1", |bytes, context| {
            ImportedBundle::new(
                ImportedProduct::new(
                    AssetProductRef::primary(context.source_id()),
                    NpakEntryKind::Raw,
                    b"fixture bundle".to_vec(),
                    Vec::new(),
                ),
                vec![ImportedProduct::new(
                    context.named_subproduct("prefab")?,
                    NpakEntryKind::Prefab,
                    bytes.to_vec(),
                    Vec::new(),
                )],
            )
        })
        .unwrap();
    let cook = || {
        cook_project_with_importers(
            project,
            ProjectTrust::Untrusted,
            importers.clone(),
            || false,
            |_| {},
        )
    };

    let mut document = SceneDocument::new("0513a100-1111-7000-8000-000000000001".parse().unwrap());
    let mut root = SceneEntity::new(
        "0513a100-1111-7000-8000-000000000002".parse().unwrap(),
        "Root",
    );
    root.set(&SpriteSource {
        image: Some(nara_asset::AssetProductRef::primary(
            MATERIAL.parse().unwrap(),
        )),
        ..Default::default()
    })
    .unwrap();
    for id in [
        "0513a100-1111-7000-8000-000000000003",
        "0513a100-1111-7000-8000-000000000004",
    ] {
        let mut child = SceneEntity::new(id.parse().unwrap(), "Child");
        child.parent = Some(root.id);
        document.entities.push(child);
    }
    document.entities.push(root);
    let cooked = cook_prefab(
        source_id,
        &document,
        &ComponentSchemaCatalog::default(),
        |_| Err("unexpected prefab"),
    )
    .unwrap();
    let slots =
        44 + 32 * (cooked.asset_dependencies.len() + cooked.deferred_asset_dependencies.len());
    let mut collision = cooked.bytes.clone();
    collision.copy_within(slots + 64..slots + 80, slots + 104);
    fs::write(&source_file, collision).unwrap();
    assert!(
        matches!(cook().unwrap_err().root_error(), DeliveryError::Asset { id, message, .. } if *id == source_id && message.contains("repeats segment"))
    );

    fs::write(&source_file, cooked.bytes).unwrap();
    assert!(
        matches!(cook().unwrap_err().root_error(), DeliveryError::WrongProductKind {
        owner: actual_owner, reference, expected: NpakEntryKind::Image, actual: NpakEntryKind::Material2d,
    } if *actual_owner == owner && *reference == AssetProductRef::primary(MATERIAL.parse().unwrap()))
    );

    let mut delegated = SceneDocument::new(document.id);
    let mut mount = SceneEntity::new(document.entities.last().unwrap().id, "Delegated root");
    mount.prefab = Some(PrefabInstance::new(PREFAB.parse().unwrap()));
    mount.set(&Target(document.entities[0].id)).unwrap();
    delegated.entities.push(mount);
    let catalog =
        ComponentSchemaCatalog::from_components([Target::type_schema().unwrap()]).unwrap();
    let mut bogus_binding = cook_prefab(source_id, &delegated, &catalog, |_| {
        Ok::<_, &str>(document.clone())
    })
    .unwrap()
    .bytes;
    // Give the root binding a known component with a non-reference root and keep its wire length.
    let component = Target::COMPONENT_ID.as_bytes();
    let offset = bogus_binding
        .windows(component.len())
        .position(|bytes| bytes == component)
        .unwrap();
    let end = offset + component.len();
    assert_eq!(&bogus_binding[end..end + 7], b"\x06<root>");
    bogus_binding[offset..end].copy_from_slice(Name::COMPONENT_ID.as_bytes());
    fs::write(&source_file, bogus_binding).unwrap();
    assert!(
        matches!(cook().unwrap_err().root_error(), DeliveryError::Asset { id, message, .. }
        if *id == source_id && message.contains("NPRF mount binding does not select an entity reference"))
    );

    let tileset = "0193a100-1111-7000-8000-000000000022";
    let frames = "0193a100-1111-7000-8000-000000000023";
    for (name, id, importer, source) in [
        ("walls.tileset.ron", tileset, "nara.tileset", format!(r#"TileSet(image: "{PNG}", layout: (tile_size: (1.0, 1.0), columns: 1, rows: 1), tiles: [(solid: true)])"#)),
        ("actor.flipbook.ron", frames, "nara.sprite-animation", r#"(clips: [(name: "idle", mode: Once, frames: [(min: (0.0, 0.0), size: (1.0, 1.0), duration_ns: 100000000)])])"#.into()),
    ] {
        fs::write(assets.join(name), source).unwrap();
        fs::write(assets.join(format!("{name}.meta")), format!(r#"AssetMeta(id: "{id}", importer: "{importer}", settings: ())"#)).unwrap();
    }
    let mut tilemap = TilemapSource {
        projection: Default::default(),
        tileset: nara_asset::AssetProductRef::primary(tileset.parse().unwrap()),
        tile_size: Vec2::ONE,
        width: 1,
        height: 1,
        origin_x: 0,
        origin_y: 0,
        layer: 0,
        cells: vec![2].into(),
    };
    let root = document.entities.last_mut().unwrap();
    root.components
        .remove(&ComponentTypeId::new(SpriteSource::COMPONENT_ID));
    root.set(&tilemap).unwrap();
    root.set(&SpriteAnimatorSource {
        set: frames.parse().unwrap(),
        clip: "missing".into(),
    })
    .unwrap();
    let assert_content_error = |document: &SceneDocument, detail: &str| {
        let cooked = cook_prefab(
            source_id,
            document,
            &ComponentSchemaCatalog::default(),
            |_| Err("unexpected prefab"),
        )
        .unwrap();
        fs::write(&source_file, cooked.bytes).unwrap();
        let error = cook().unwrap_err();
        let DeliveryError::Asset { id, message, .. } = error.root_error() else {
            panic!("expected content error for {owner}, got {error}");
        };
        assert_eq!(*id, source_id);
        assert!(message.contains(&owner.to_string()), "{message}");
        assert!(message.contains(detail), "{message}");
    };
    assert_content_error(&document, "selects tile 2");
    tilemap.cells.0[0] = 1;
    document.entities.last_mut().unwrap().set(&tilemap).unwrap();
    assert_content_error(&document, r#"unknown clip "missing""#);
}

#[test]
fn cook_requires_the_prefab_importer_for_instance_sources() {
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path();
    fixture(project);
    let cook = || cook_project(project, ProjectTrust::Untrusted, || false, |_| {});
    let report = cook().unwrap();
    let archive = fs::read(&report.archive).unwrap();

    let sidecar = project.join("assets/node.prefab.ron.meta");
    let original = fs::read_to_string(&sidecar).unwrap();
    fs::write(&sidecar, original.replace("nara.prefab", "fixture.prefab")).unwrap();
    assert!(matches!(
        cook(),
        Err(DeliveryError::Prefab(error)) if matches!(
            error.as_ref(),
            PrefabError::Load { asset, message }
            if *asset == PREFAB.parse().unwrap()
                && message.contains("expected nara.prefab")
                && message.contains("found fixture.prefab")
        )
    ));
    assert_eq!(fs::read(report.archive).unwrap(), archive);
}

#[test]
fn cook_nic1_invalidates_scene_when_deep_leaf_mount_under_variant_changes() {
    use nara_render_data::RenderLayers;
    use nara_scene::cooked::CookedRegistry;

    const RACK: &str = "0193a100-1111-7000-8000-000000000101";
    const ENEMY_BASE: &str = "0193a100-1111-7000-8000-000000000102";
    const BOSS_VARIANT: &str = "0193a100-1111-7000-8000-000000000103";

    let temp = tempfile::tempdir().unwrap();
    let project = temp.path();
    let assets = project.join("assets");
    fs::create_dir(&assets).unwrap();
    fs::write(
        project.join("nara.toml"),
        format!(
            "[project]\nname = 'DeepPrefabCache'\nversion = '0.1.0'\n[delivery]\nscenes = ['{ENTRY}']\n"
        ),
    )
    .unwrap();

    let write_asset = |filename: &str, id: &str, importer: &str, source: &str| {
        fs::write(assets.join(filename), source).unwrap();
        fs::write(
            assets.join(format!("{filename}.meta")),
            format!(r#"AssetMeta(id: "{id}", importer: "{importer}", settings: ())"#),
        )
        .unwrap();
    };

    let rack_source = |mask: u32| {
        format!(
            r#"Prefab(version: 1, id: "0513a100-1111-7000-8000-000000000201",
                entities: [(id: "0513a100-1111-7000-8000-000000000202", name: "WeaponRack",
                    components: {{"nara.RenderLayers": {mask}}})])"#
        )
    };
    let enemy_base_source = |mask: u32| {
        format!(
            r#"Prefab(version: 1, id: "0513a100-1111-7000-8000-000000000203",
                assets: {{"rack": (id: "{RACK}", hint: "weapon_rack.prefab.ron")}},
                entities: [
                    (id: "0513a100-1111-7000-8000-000000000204", name: "EnemyBase",
                        components: {{"nara.RenderLayers": {mask}}}),
                    (id: "0513a100-1111-7000-8000-000000000205", name: "RackMount",
                        parent: Some("0513a100-1111-7000-8000-000000000204"), prefab: "@rack"),
                ])"#
        )
    };
    let boss_variant_source = format!(
        r#"Prefab(version: 1, id: "0513a100-1111-7000-8000-000000000206",
            variant: (base_prefab: "{ENEMY_BASE}"))"#
    );
    let scene_source = format!(
        r#"Scene(version: 1, id: "0513a100-1111-7000-8000-000000000207",
            assets: {{"boss": (id: "{BOSS_VARIANT}", hint: "boss.prefab.ron")}},
            entities: [
                (id: "0513a100-1111-7000-8000-000000000208", name: "BossA", prefab: "@boss"),
                (id: "0513a100-1111-7000-8000-000000000209", name: "BossB", prefab: "@boss"),
            ])"#
    );

    write_asset(
        "weapon_rack.prefab.ron",
        RACK,
        "nara.prefab",
        &rack_source(8),
    );
    write_asset(
        "enemy_base.prefab.ron",
        ENEMY_BASE,
        "nara.prefab",
        &enemy_base_source(4),
    );
    write_asset(
        "boss.prefab.ron",
        BOSS_VARIANT,
        "nara.prefab",
        &boss_variant_source,
    );
    write_asset("entry.scene.ron", ENTRY, "nara.scene", &scene_source);

    let read_masks = |archive_path: &std::path::Path| -> Vec<u64> {
        let archive = NpakArchive::open(archive_path).unwrap();
        let bytes = archive
            .read_kind(ENTRY.parse().unwrap(), NpakEntryKind::Scene)
            .unwrap();
        let mut registry = CookedRegistry::new();
        registry
            .register_builtins()
            .unwrap()
            .register::<RenderLayers>()
            .unwrap();
        let mut world = nara_ecs::World::new();
        CookedScene::parse(&bytes)
            .unwrap()
            .instantiate(&mut world, &registry)
            .unwrap();
        let mut masks: Vec<u64> = world
            .query::<&RenderLayers>()
            .iter(&world)
            .map(|layers| layers.0.bits())
            .collect();
        masks.sort_unstable();
        masks
    };

    // Cook 1: cold cook produces [4, 4, 8, 8].
    let first = cook_project(project, ProjectTrust::Untrusted, || false, |_| {}).unwrap();
    assert_eq!(first.cache_misses, 1);
    assert_eq!(read_masks(&first.archive), [4, 4, 8, 8]);

    // Cook 2: unchanged inputs MUST hit NIC1 cache cleanly.
    let second = cook_project(project, ProjectTrust::Untrusted, || false, |_| {}).unwrap();
    assert_eq!((second.cache_hits, second.cache_misses), (1, 0));

    // Cook 3: editing deep leaf `weapon_rack.prefab.ron` MUST invalidate NIC1 even though
    // `boss.prefab.ron` was resolved through PrefabResolverCache (two Boss instances!).
    fs::write(assets.join("weapon_rack.prefab.ron"), rack_source(64)).unwrap();
    let third = cook_project(project, ProjectTrust::Untrusted, || false, |_| {}).unwrap();
    assert_eq!((third.cache_hits, third.cache_misses), (0, 1));
    assert_eq!(read_masks(&third.archive), [4, 4, 64, 64]);

    // Cook 4: editing intermediate `enemy_base.prefab.ron` MUST also invalidate NIC1.
    fs::write(assets.join("enemy_base.prefab.ron"), enemy_base_source(16)).unwrap();
    let fourth = cook_project(project, ProjectTrust::Untrusted, || false, |_| {}).unwrap();
    assert_eq!((fourth.cache_hits, fourth.cache_misses), (0, 1));
    assert_eq!(read_masks(&fourth.archive), [16, 16, 64, 64]);
}
