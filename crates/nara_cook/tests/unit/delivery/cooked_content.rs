use super::*;

#[test]
fn builtin_audio_clip_source_cooks_and_spawns_from_the_archive() {
    use nara_app::App;
    use nara_asset::{AssetAppExt, AssetPlugin};
    use nara_audio::{AudioClipSource, AudioPlugin};
    use nara_reflect::ComponentRegistryPlugin;
    use nara_scene::authoring::SceneEntity;
    use nara_scene::cooked::boot::open_scene_archive;
    use nara_scene::{SceneInstantiateOptions, SceneManager, ScenePlugin, instantiate_scene_sync};

    const SCENE: &str = "0193a100-6666-7000-8000-000000000021";
    const CLIP: &str = "0193a100-6666-7000-8000-000000000022";
    const ENTITY: &str = "0193a100-6666-7000-8000-000000000023";

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let assets = root.join("assets");
    fs::create_dir(&assets).unwrap();
    fs::write(root.join("nara.toml"), format!(
        "[project]\nname = 'Audio preview'\nversion = '0.1.0'\n[delivery]\nscenes = ['{SCENE}']\n",
    )).unwrap();
    fs::write(
        assets.join("cue.wav"),
        include_bytes!("../../fixtures/cue.wav"),
    )
    .unwrap();
    fs::write(
        assets.join("cue.wav.meta"),
        format!(r#"AssetMeta(id: "{CLIP}", importer: "nara.audio", settings: ())"#,),
    )
    .unwrap();
    let source = AudioClipSource {
        clip: CLIP.parse().unwrap(),
        bus: "sfx".into(),
        volume: 1.0,
        looping: false,
        autoplay: false,
        spatial: false,
    };
    let mut document = SceneDocument::new(SCENE.parse().unwrap());
    let entity_id = ENTITY.parse().unwrap();
    let mut entity = SceneEntity::new(entity_id, "Cue");
    entity.set(&source).unwrap();
    document.entities.push(entity);
    let schemas = crate::schema::scene_schemas(&ComponentSchemaCatalog::default()).unwrap();
    document
        .write_with(assets.join("level.scene.ron"), &schemas)
        .unwrap();
    fs::write(
        assets.join("level.scene.ron.meta"),
        format!(r#"AssetMeta(id: "{SCENE}", importer: "nara.scene", settings: ())"#,),
    )
    .unwrap();

    let report = cook_project(root, ProjectTrust::Untrusted, || false, |_| {}).unwrap();
    let mut app = App::new();
    app.add_plugins((
        AssetPlugin,
        ComponentRegistryPlugin,
        ScenePlugin,
        AudioPlugin::mock(),
    ))
    .unwrap();
    app.set_asset_source(open_scene_archive(report.archive).unwrap())
        .unwrap();
    let world = app.world_mut().unwrap();
    let spawned = instantiate_scene_sync(
        world,
        SCENE.parse().unwrap(),
        SceneInstantiateOptions::default(),
    )
    .unwrap();
    assert!(spawned.skipped_components.is_empty());
    assert!(spawned.skipped_dependencies.is_empty());
    let entity = world
        .resource::<SceneManager>()
        .entities(spawned.instance)
        .unwrap()[&entity_id];
    assert_eq!(world.get::<AudioClipSource>(entity), Some(&source));
}

#[test]
fn wave6_loc_table_audiomix_and_nimg_v1_cook_and_pack_end_to_end() {
    use nara_app::App;
    use nara_asset::{
        AssetAppExt, AssetPlugin, AssetStates, Assets, RuntimeAssetSource, load_asset_sync,
    };
    use nara_audio::{AudioMixAsset, AudioPlugin};
    use nara_content::{
        loc::{LocaleId, LocalizationCatalog, LocalizationPlugin},
        table::{DataTableAsset, DataTablePlugin, TableKey},
    };

    const LOC_ID: &str = "0193a100-6666-7000-8000-000000000001";
    const TABLE_ID: &str = "0193a100-6666-7000-8000-000000000002";
    const MIX_ID: &str = "0193a100-6666-7000-8000-000000000003";
    const ICON_ID: &str = "0193a100-6666-7000-8000-000000000004";

    let temp = tempfile::tempdir().unwrap();
    let project = temp.path();
    let assets = project.join("assets");
    fs::create_dir_all(&assets).unwrap();

    fs::write(
        assets.join("icon.png"),
        include_bytes!("../../fixtures/power-cell.png"),
    )
    .unwrap();
    fs::write(
        assets.join("icon.png.meta"),
        format!(r#"AssetMeta(id: "{ICON_ID}", importer: "nara.image", settings: ())"#),
    )
    .unwrap();

    fs::write(
        assets.join("en.loc.ron"),
        r#"(
    version: 1,
    locale: "en-US",
    fallbacks: [],
    entries: {
        "ui.hello": Text("Hello, {name}!"),
    },
)"#,
    )
    .unwrap();
    fs::write(
        assets.join("en.loc.ron.meta"),
        format!(r#"AssetMeta(id: "{LOC_ID}", importer: "nara.localization", settings: ())"#),
    )
    .unwrap();

    fs::write(
        assets.join("items.table.ron"),
        format!(
            r#"(
    version: 1,
    table_id: "items",
    primary_key: "id",
    columns: [
        (name: "id", kind: String),
        (name: "icon", kind: AssetRef, required: true),
    ],
    rows: [
        {{
            "id": "cell",
            "icon": "{ICON_ID}",
        }},
    ],
)"#
        ),
    )
    .unwrap();
    fs::write(
        assets.join("items.table.ron.meta"),
        format!(r#"AssetMeta(id: "{TABLE_ID}", importer: "nara.data-table", settings: ())"#),
    )
    .unwrap();

    fs::write(
        assets.join("main.audiomix.ron"),
        r#"AudioMixSource(
    version: 1,
    master: (volume: 1.0, profile: Some(Custom((
        ceiling_db: -0.5,
        lookahead_ms: 5.0,
        attack_ms: 2.0,
        release_ms: 60.0,
        enabled: true,
    ))), effects: []),
    reverb_sends: [
        (name: "room", config: (feedback: 0.5, damping: 0.4, stereo_width: 1.0, pre_filter_hz: None, gain: 0.8)),
    ],
    buses: [
        (name: "sfx", volume: 0.9, effects: [], send_levels: {"room": 0.25}, ducking: None),
    ],
    snapshots: {},
)"#,
    )
    .unwrap();
    fs::write(
        assets.join("main.audiomix.ron.meta"),
        format!(r#"AssetMeta(id: "{MIX_ID}", importer: "nara.audio-mix", settings: ())"#),
    )
    .unwrap();

    fs::write(
        project.join("nara.toml"),
        format!(
            "[project]\nname = \"Wave6Delivery\"\nversion = \"0.1.0\"\n[delivery]\nscenes = []\nassets = [\"{LOC_ID}\", \"{TABLE_ID}\", \"{MIX_ID}\"]\n"
        ),
    )
    .unwrap();

    let report = cook_project(project, ProjectTrust::Untrusted, || false, |_| {}).unwrap();
    // Table pulls icon.png into the cooked archive automatically.
    assert_eq!(report.assets, 4);
    let archive = NpakArchive::open(&report.archive).unwrap();
    let icon_bytes = archive
        .read_kind(ICON_ID.parse().unwrap(), NpakEntryKind::Image)
        .unwrap();
    assert_eq!(&icon_bytes[..6], b"NIMG\x01\x00");

    let loc_bytes = archive
        .read_kind(LOC_ID.parse().unwrap(), NpakEntryKind::LocalizationCatalog)
        .unwrap();
    assert_eq!(&loc_bytes[..6], b"NLOC\x01\x00");
    let loc = LocalizationCatalog::from_cooked(&loc_bytes).unwrap();
    assert_eq!(loc.locale(), &LocaleId::parse("en-US").unwrap());

    let mix_bytes = archive
        .read_kind(MIX_ID.parse().unwrap(), NpakEntryKind::AudioMix)
        .unwrap();
    assert_eq!(&mix_bytes[..6], b"NAMX\x01\x00");
    AudioMixAsset::from_cooked(&mix_bytes).unwrap();

    let mut app = App::new();
    app.add_plugins((
        AssetPlugin,
        LocalizationPlugin,
        DataTablePlugin,
        AudioPlugin::mock(),
    ))
    .unwrap();
    app.set_asset_source(RuntimeAssetSource::from_npak_archive(archive.into()))
        .unwrap();
    let table_handle =
        load_asset_sync::<DataTableAsset>(app.world_mut().unwrap(), TABLE_ID.parse().unwrap())
            .unwrap();
    let loc_handle =
        load_asset_sync::<LocalizationCatalog>(app.world_mut().unwrap(), LOC_ID.parse().unwrap())
            .unwrap();
    let mix_handle =
        load_asset_sync::<AudioMixAsset>(app.world_mut().unwrap(), MIX_ID.parse().unwrap())
            .unwrap();
    assert!(
        app.world()
            .resource::<Assets<LocalizationCatalog>>()
            .get(loc_handle)
            .is_some()
    );
    assert!(
        app.world()
            .resource::<Assets<AudioMixAsset>>()
            .get(mix_handle)
            .is_some()
    );
    let table = app
        .world()
        .resource::<Assets<DataTableAsset>>()
        .get(table_handle)
        .unwrap();
    assert!(table.get(&TableKey::String("cell".into())).is_some());
    let deps = app
        .world()
        .resource::<AssetStates>()
        .state(table_handle.id())
        .unwrap()
        .dependencies();
    assert_eq!(deps, &[AssetProductRef::primary(ICON_ID.parse().unwrap())]);
}

#[test]
fn wave7_tileset_rules_mesh2d_nav2d_and_timeline_cook_and_pack_end_to_end() {
    use std::sync::Arc;

    use nara_animation::{
        AnimationPlugin,
        timeline::{TimelineAsset, TimelinePlugin},
    };
    use nara_app::App;
    use nara_asset::{
        AssetAppExt, AssetPlugin, AssetStates, Assets, RuntimeAssetSource, load_asset_sync,
        tilemap::{TileIndex, TileSetAsset, TileSetLoader, TileTerrainId},
    };
    use nara_core::Vec2;
    use nara_nav::{Nav2dPlugin, NavMesh2dAsset, NavMesh2dQuery, NavQueryFilter};
    use nara_render_data::mesh2d::{Mesh2dAsset, Mesh2dLoader, Mesh2dSource};
    use nara_scene::{authoring::SceneEntity, spatial::Transform};

    const SCENE_ID: &str = "0193a100-7777-7000-8000-000000000001";
    const MESH2D_ID: &str = "0193a100-7777-7000-8000-000000000002";
    const ATLAS_ID: &str = "0193a100-7777-7000-8000-000000000003";
    const TILESET_ID: &str = "0193a100-7777-7000-8000-000000000004";
    const NAV2D_ID: &str = "0193a100-7777-7000-8000-000000000005";
    const TIMELINE_ID: &str = "0193a100-7777-7000-8000-000000000006";
    const SFX_ID: &str = "0193a100-7777-7000-8000-000000000007";
    const ENTITY_ID: &str = "0193a100-7777-7000-8000-000000000011";

    let temp = tempfile::tempdir().unwrap();
    let project = temp.path();
    let assets = project.join("assets");
    fs::create_dir_all(&assets).unwrap();

    fs::write(
        assets.join("atlas.png"),
        include_bytes!("../../fixtures/power-cell.png"),
    )
    .unwrap();
    fs::write(
        assets.join("atlas.png.meta"),
        format!(r#"AssetMeta(id: "{ATLAS_ID}", importer: "nara.image", settings: ())"#),
    )
    .unwrap();

    fs::write(
        assets.join("cue.wav"),
        include_bytes!("../../fixtures/cue.wav"),
    )
    .unwrap();
    fs::write(
        assets.join("cue.wav.meta"),
        format!(r#"AssetMeta(id: "{SFX_ID}", importer: "nara.audio", settings: ())"#),
    )
    .unwrap();

    fs::write(
        assets.join("ribbon.mesh2d.ron"),
        r#"Mesh2d(
    version: 1,
    vertices: [
        (position: (0.0, 0.0), uv: (0.0, 0.0), color: (1.0, 1.0, 1.0, 1.0)),
        (position: (2.0, 0.0), uv: (1.0, 0.0), color: (1.0, 1.0, 1.0, 1.0)),
        (position: (1.0, 2.0), uv: (0.5, 1.0), color: (1.0, 1.0, 1.0, 1.0)),
    ],
    indices: [0, 1, 2],
)"#,
    )
    .unwrap();
    fs::write(
        assets.join("ribbon.mesh2d.ron.meta"),
        format!(r#"AssetMeta(id: "{MESH2D_ID}", importer: "nara.mesh2d", settings: ())"#),
    )
    .unwrap();

    let mut scene = SceneDocument::new(SCENE_ID.parse().unwrap());
    let mut ribbon = SceneEntity::new(ENTITY_ID.parse().unwrap(), "Ribbon");
    ribbon.set(&Transform::default()).unwrap();
    ribbon
        .set(&Mesh2dSource {
            mesh: AssetProductRef::primary(MESH2D_ID.parse().unwrap()),
            texture: Some(AssetProductRef::primary(ATLAS_ID.parse().unwrap())),
            tint: nara_core::Color::WHITE,
            alpha_mode: nara_render_data::AlphaMode::Blend(nara_asset::BlendMode::Straight),
            z_order: 0.0,
        })
        .unwrap();
    scene.entities.push(ribbon);
    let schemas = crate::schema::scene_schemas(&ComponentSchemaCatalog::default()).unwrap();
    fs::write(
        assets.join("arena.scene.ron"),
        scene.to_ron_with(&schemas).unwrap(),
    )
    .unwrap();
    fs::write(
        assets.join("arena.scene.ron.meta"),
        format!(r#"AssetMeta(id: "{SCENE_ID}", importer: "nara.scene", settings: ())"#),
    )
    .unwrap();

    fs::write(
        assets.join("ground.tileset.ron"),
        format!(
            r#"TileSet(
    image: "{ATLAS_ID}",
    layout: TileAtlasLayout(tile_size: (16.0, 16.0), columns: 2, rows: 1),
    tiles: [(), (solid: true)],
    terrains: [(name: "grass", default_tile: (0))],
    rules: [
        (
            terrain: (0),
            priority: 10,
            neighbors: (n: Empty),
            candidates: [(tile: (1), weight: 1)],
        ),
    ],
)"#
        ),
    )
    .unwrap();
    fs::write(
        assets.join("ground.tileset.ron.meta"),
        format!(r#"AssetMeta(id: "{TILESET_ID}", importer: "nara.tileset", settings: ())"#),
    )
    .unwrap();

    fs::write(
        assets.join("arena.nav2d.ron"),
        r#"(
    version: 1,
    walkable: [[(0.0, 0.0), (10.0, 0.0), (10.0, 10.0), (0.0, 10.0)]],
    settings: (agent_radius: 0.25),
)"#,
    )
    .unwrap();
    fs::write(
        assets.join("arena.nav2d.ron.meta"),
        format!(r#"AssetMeta(id: "{NAV2D_ID}", importer: "nara.nav-mesh-2d", settings: ())"#),
    )
    .unwrap();

    fs::write(
        assets.join("intro.timeline.ron"),
        format!(
            r#"(
    version: 1,
    duration: 2.0,
    tracks: [
        Signal(name: "beat", markers: [(time_secs: 0.5, name: "start")]),
        AudioCue(markers: [
            (
                time_secs: 1.0,
                clip: "{SFX_ID}",
                bus: "sfx",
                volume: 0.8,
                pitch: 1.0,
                target: SelfEntity,
            ),
        ]),
    ],
)"#
        ),
    )
    .unwrap();
    fs::write(
        assets.join("intro.timeline.ron.meta"),
        format!(r#"AssetMeta(id: "{TIMELINE_ID}", importer: "nara.timeline", settings: ())"#),
    )
    .unwrap();

    fs::write(
        project.join("nara.toml"),
        format!(
            "[project]\nname = \"Wave7Delivery\"\nversion = \"0.1.0\"\n[delivery]\nscenes = [\"{SCENE_ID}\"]\nassets = [\"{TILESET_ID}\", \"{NAV2D_ID}\", \"{TIMELINE_ID}\"]\n"
        ),
    )
    .unwrap();

    let report = cook_project(project, ProjectTrust::Untrusted, || false, |_| {}).unwrap();
    // Scene pulls ribbon.mesh2d.ron + atlas.png; Timeline pulls cue.wav automatically.
    assert_eq!(report.assets, 7);

    let archive = NpakArchive::open(&report.archive).unwrap();
    let mesh_bytes = archive
        .read_kind(MESH2D_ID.parse().unwrap(), NpakEntryKind::Mesh2d)
        .unwrap();
    assert_eq!(&mesh_bytes[..8], b"NMS2\x01\x00\x00\x00");

    let tileset_bytes = archive
        .read_kind(TILESET_ID.parse().unwrap(), NpakEntryKind::TileSet)
        .unwrap();
    assert_eq!(&tileset_bytes[..6], b"NTLS\x01\x00");

    let nav_bytes = archive
        .read_kind(NAV2D_ID.parse().unwrap(), NpakEntryKind::NavMesh2d)
        .unwrap();
    assert_eq!(&nav_bytes[..8], b"HODXBN\x01\x00");

    let timeline_bytes = archive
        .read_kind(TIMELINE_ID.parse().unwrap(), NpakEntryKind::Timeline)
        .unwrap();
    assert_eq!(&timeline_bytes[..6], b"NTML\x01\x00");
    assert!(
        archive
            .read_kind(SFX_ID.parse().unwrap(), NpakEntryKind::Audio)
            .is_ok()
    );

    let mut app = App::new();
    app.add_plugins((
        nara_reflect::ComponentRegistryPlugin,
        AssetPlugin,
        AnimationPlugin,
        Nav2dPlugin,
        TimelinePlugin,
    ))
    .unwrap();
    app.register_asset_loader(Mesh2dLoader).unwrap();
    app.register_asset_loader(TileSetLoader).unwrap();
    app.set_asset_source(RuntimeAssetSource::from_npak_archive(archive.into()))
        .unwrap();

    let world = app.world_mut().unwrap();
    let mesh_handle = load_asset_sync::<Mesh2dAsset>(world, MESH2D_ID.parse().unwrap()).unwrap();
    let tileset_handle =
        load_asset_sync::<TileSetAsset>(world, TILESET_ID.parse().unwrap()).unwrap();
    let nav_handle = load_asset_sync::<NavMesh2dAsset>(world, NAV2D_ID.parse().unwrap()).unwrap();
    let timeline_handle =
        load_asset_sync::<TimelineAsset>(world, TIMELINE_ID.parse().unwrap()).unwrap();

    let mesh = world
        .resource::<Assets<Mesh2dAsset>>()
        .get(mesh_handle)
        .unwrap();
    assert_eq!(mesh.vertices().len(), 3);
    assert_eq!(mesh.indices(), &[0, 1, 2]);

    let tileset = world
        .resource::<Assets<TileSetAsset>>()
        .get(tileset_handle)
        .unwrap();
    assert_eq!(tileset.terrains.len(), 1);
    assert_eq!(tileset.rules.len(), 1);
    assert_eq!(
        tileset.resolve_rule_tile(TileTerrainId(0), [None; 8], 0),
        Some(TileIndex(1).into())
    );

    let nav = world
        .resource::<Assets<NavMesh2dAsset>>()
        .get(nav_handle)
        .unwrap();
    let nav_query = NavMesh2dQuery::new(Arc::new(nav.clone())).unwrap();
    let path = nav_query
        .find_path(
            Vec2::new(1.0, 1.0),
            Vec2::new(9.0, 9.0),
            &NavQueryFilter::default(),
        )
        .unwrap();
    assert!(path.points().len() >= 2);

    let timeline = world
        .resource::<Assets<TimelineAsset>>()
        .get(timeline_handle)
        .unwrap();
    assert_eq!(timeline.duration(), 2.0);
    let timeline_deps = world
        .resource::<AssetStates>()
        .state(timeline_handle.id())
        .unwrap()
        .dependencies();
    assert_eq!(
        timeline_deps,
        &[AssetProductRef::primary(SFX_ID.parse().unwrap())]
    );
}

#[test]
fn tilemap_terrain_intent_cooks_validates_and_matches_editor_preview_bit_for_bit() {
    use nara_asset::tilemap::{TileSetAsset, TileTerrainId};
    use nara_core::Vec2;
    use nara_reflect::PackedU16;
    use nara_scene::{
        authoring::SceneEntity,
        components::{TilemapSource, TilemapTerrainIntent},
        cooked::CookedRegistry,
        spatial::Transform,
    };

    const SCENE_ID: &str = "0193a100-7778-7000-8000-000000000001";
    const ATLAS_ID: &str = "0193a100-7778-7000-8000-000000000002";
    const TILESET_ID: &str = "0193a100-7778-7000-8000-000000000003";
    const ENTITY_ID: &str = "0193a100-7778-7000-8000-000000000011";

    let temp = tempfile::tempdir().unwrap();
    let project = temp.path();
    let assets = project.join("assets");
    fs::create_dir_all(&assets).unwrap();

    fs::write(
        assets.join("atlas.png"),
        include_bytes!("../../fixtures/power-cell.png"),
    )
    .unwrap();
    fs::write(
        assets.join("atlas.png.meta"),
        format!(r#"AssetMeta(id: "{ATLAS_ID}", importer: "nara.image", settings: ())"#),
    )
    .unwrap();

    let tileset_ron = format!(
        r#"TileSet(
    image: "{ATLAS_ID}",
    layout: TileAtlasLayout(tile_size: (16.0, 16.0), columns: 6, rows: 1),
    tiles: [(), (), (), (), (), ()],
    terrains: [
        (name: "grass", default_tile: (0)),
        (name: "moss", default_tile: (1)),
    ],
    rules: [
        (
            terrain: (0),
            priority: 10,
            neighbors: (e: DifferentTerrain),
            candidates: [(tile: (2), weight: 1)],
        ),
        (
            terrain: (1),
            priority: 10,
            neighbors: (w: DifferentTerrain),
            candidates: [(tile: (2), weight: 1)],
        ),
        (
            terrain: (0),
            priority: 5,
            neighbors: (ne: DifferentTerrain),
            candidates: [(tile: (3), weight: 1), (tile: (4), weight: 3)],
        ),
    ],
)"#
    );
    let tileset = TileSetAsset::from_ron(&tileset_ron).unwrap();
    fs::write(assets.join("terrain.tileset.ron"), &tileset_ron).unwrap();
    fs::write(
        assets.join("terrain.tileset.ron.meta"),
        format!(r#"AssetMeta(id: "{TILESET_ID}", importer: "nara.tileset", settings: ())"#),
    )
    .unwrap();

    let grass = Some(TileTerrainId(0));
    let moss = Some(TileTerrainId(1));
    let terrains = [
        grass, grass, moss, moss, grass, grass, moss, None, grass, None, moss, moss,
    ];
    let intent = TilemapTerrainIntent::from_terrains(42_019, &terrains);
    let mut map = TilemapSource {
        projection: Default::default(),
        tileset: AssetProductRef::primary(TILESET_ID.parse().unwrap()),
        tile_size: Vec2::splat(16.0),
        width: 4,
        height: 3,
        origin_x: -2,
        origin_y: 5,
        layer: 0,
        cells: PackedU16(vec![0; 12]),
    };
    // Place a manual non-terrain tile at index 7 (where terrain intent is None).
    map.cells.0[7] = 6;
    map.cells.0 = intent.resolve_tilemap(&map, &tileset).unwrap();
    assert_eq!(map.cells.0[7], 6);

    let schemas = crate::schema::scene_schemas(&ComponentSchemaCatalog::default()).unwrap();
    let write_scene = |map: &TilemapSource, intent: &TilemapTerrainIntent| {
        let mut scene = SceneDocument::new(SCENE_ID.parse().unwrap());
        let mut entity = SceneEntity::new(ENTITY_ID.parse().unwrap(), "Ground");
        entity.set(&Transform::default()).unwrap();
        entity.set(map).unwrap();
        entity.set(intent).unwrap();
        scene.entities.push(entity);
        fs::write(
            assets.join("terrain.scene.ron"),
            scene.to_ron_with(&schemas).unwrap(),
        )
        .unwrap();
    };
    write_scene(&map, &intent);
    fs::write(
        assets.join("terrain.scene.ron.meta"),
        format!(r#"AssetMeta(id: "{SCENE_ID}", importer: "nara.scene", settings: ())"#),
    )
    .unwrap();
    fs::write(
        project.join("nara.toml"),
        format!(
            "[project]\nname = \"TerrainIntentCook\"\nversion = \"0.1.0\"\n[delivery]\nscenes = [\"{SCENE_ID}\"]\n"
        ),
    )
    .unwrap();

    let report = cook_project(project, ProjectTrust::Untrusted, || false, |_| {}).unwrap();
    let archive = NpakArchive::open(&report.archive).unwrap();
    let scene_bytes = archive
        .read_kind(SCENE_ID.parse().unwrap(), NpakEntryKind::Scene)
        .unwrap();
    let cooked_tileset = TileSetAsset::from_cooked(
        &archive
            .read_kind(TILESET_ID.parse().unwrap(), NpakEntryKind::TileSet)
            .unwrap(),
    )
    .unwrap();
    let mut registry = CookedRegistry::new();
    registry.register_builtins().unwrap();
    let cooked_scene = CookedScene::parse(&scene_bytes).unwrap();
    let prepared = cooked_scene.prepare(&registry).unwrap();
    let row = prepared.rows().next().unwrap();
    let cooked_map = row.get::<TilemapSource>().unwrap();
    let cooked_intent = row.get::<TilemapTerrainIntent>().unwrap();

    assert_eq!(cooked_intent, &intent);
    assert_eq!(cooked_intent.seed, 42_019);
    let reresolved = cooked_intent
        .resolve_tilemap(cooked_map, &cooked_tileset)
        .unwrap();
    assert_eq!(reresolved, cooked_map.cells.0);
    assert_eq!(reresolved, map.cells.0);
    assert_eq!(reresolved[7], 6);

    // An in-range but stale terrain tile must fail even with a cached tileset product.
    let mut stale = map.clone();
    stale.cells.0[0] = if map.cells.0[0] == 1 { 2 } else { 1 };
    write_scene(&stale, &intent);
    assert!(matches!(
        cook_project(project, ProjectTrust::Untrusted, || false, |_| {}),
        Err(crate::delivery::DeliveryError::Asset { message, .. })
            if message.contains("stale TilemapSource.cells[0]") && message.contains(TILESET_ID)
    ));

    // Mismatched terrain intent grid size must be rejected during Cook.
    let short_intent = TilemapTerrainIntent {
        seed: 42_019,
        cells: PackedU16(vec![0; 11]),
    };
    write_scene(&map, &short_intent);
    assert!(cook_project(project, ProjectTrust::Untrusted, || false, |_| {}).is_err());

    // Out-of-range terrain ID must be rejected against the cooked tileset's terrain count.
    let mut bad_terrain_intent = intent;
    bad_terrain_intent.set_terrain(0, Some(TileTerrainId(2)));
    write_scene(&map, &bad_terrain_intent);
    assert!(cook_project(project, ProjectTrust::Untrusted, || false, |_| {}).is_err());
}

#[test]
fn namx_graph_fingerprint_invalidates_a_warm_pre_graph_cache_entry() {
    use nara_asset::{
        AUDIO_MIX_IMPORTER, AssetMeta, ImportContext, ImportedBundle, ImporterRegistry,
        cook::ImportCache,
    };
    let temp = tempfile::tempdir().unwrap();
    let cache = ImportCache::new(temp.path()).unwrap();
    let mut old = ImporterRegistry::default();
    old.register_limited_path_independent_adapter_with_extensions(
        AUDIO_MIX_IMPORTER,
        "nara.audio-mix.namx.v1",
        nara_audio::MAX_AUDIO_MIX_SOURCE_BYTES,
        nara_asset::AUDIO_MIX_EXTENSIONS,
        |_, c| {
            Ok(ImportedBundle::primary_only(
                c.source_id(),
                NpakEntryKind::AudioMix,
                b"stale".to_vec(),
                vec![],
            ))
        },
    )
    .unwrap();
    let meta = AssetMeta::from_ron(format!(
        r#"(id:"{ENTRY}", importer:"nara.audio-mix", settings:())"#
    ))
    .unwrap();
    let ctx = ImportContext::new(&meta, "test");
    let src = b"(version:1)";
    let current = default_importers().unwrap();
    assert_eq!(
        current.get(AUDIO_MIX_IMPORTER).unwrap().version(),
        "nara.audio-mix.graph.namx.v1"
    );
    for (registry, expected, valid) in [
        (&old, false, false),
        (&old, true, false),
        (&current, false, true),
        (&current, true, true),
    ] {
        let (bundle, hit) = cache.get_or_import_bundle(registry, src, &ctx).unwrap();
        assert_eq!(hit, expected);
        assert_eq!(
            nara_audio::AudioMixAsset::from_cooked(&bundle.primary().bytes).is_ok(),
            valid
        );
    }
}
#[test]
fn namx_streaming_links_are_codec_checked_and_only_stream_exclusive_links_bypass_pcm_limit() {
    use nara_asset::AssetProductRef;
    use nara_audio::AudioMixAsset;
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let assets = root.join("assets");
    fs::create_dir(&assets).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='music-fixture'\nversion='0.1.0'\n",
    )
    .unwrap();
    fs::write(
        root.join("nara.toml"),
        format!(
            "[project]\nname='Music'\nversion='0.1.0'\n[delivery]\nscenes=[]\nassets=['{ENTRY}']\n"
        ),
    )
    .unwrap();
    for (name, id, importer) in [
        ("mix.audiomix.ron", ENTRY, "nara.audio-mix"),
        ("long.ogg", PNG, "nara.audio"),
        ("short.wav", MATERIAL, "nara.audio"),
    ] {
        fs::write(
            assets.join(format!("{name}.meta")),
            format!(r#"(id:"{id}",importer:"{importer}",settings:())"#),
        )
        .unwrap();
    }
    fs::write(
        assets.join("long.ogg"),
        include_bytes!("../../fixtures/long-stream.ogg"),
    )
    .unwrap();
    fs::write(
        assets.join("short.wav"),
        include_bytes!("../../fixtures/cue.wav"),
    )
    .unwrap();
    let source = |id: &str, mode: &str| {
        let stingers = if mode == "Stem" {
            String::new()
        } else {
            format!(r#",stingers:[(name:"cue",clip:"{id}",mode:{mode})]"#)
        };
        format!(
            r#"(version:1,music:Some((initial_state:"a",stems:[(name:"bed",clip:"{id}",mode:Streaming)],
                segments:[(name:"loop",start_frame:0,end_frame:128)],
                states:[(name:"a",segment:"loop",weights:{{"bed":1.0}})]{stingers})))"#
        )
    };
    let cook = |id: &str, mode: &str| {
        fs::write(assets.join("mix.audiomix.ron"), source(id, mode)).unwrap();
        cook_project(root, ProjectTrust::Untrusted, || false, |_| {})
    };
    assert!(
        cook(PNG, "Streaming")
            .unwrap_err()
            .to_string()
            .contains("stingers require resident")
    );
    for hits in [0, 2] {
        let report = cook(PNG, "Stem").unwrap();
        assert_eq!(report.cache_hits, hits);
        assert_eq!(report.assets, 2);
    }
    for (id, mode, message) in [
        (PNG, "Resident", "static PCM"),
        (MATERIAL, "Stem", "Ogg Vorbis"),
        (UNUSED, "Stem", UNUSED),
    ] {
        let err = cook(id, mode).err().unwrap().to_string();
        assert!(err.contains(message), "{err}");
        if id != UNUSED {
            let diagnostics = crate::check::check_project(root).unwrap();
            assert!(
                format!("{diagnostics:?}").contains(message),
                "{diagnostics:?}"
            );
        }
    }
    assert!(cook(ENTRY, "Stem").is_err());
    // Start the resident cue from the shipped archive with the runtime director.
    {
        use nara_asset::{AssetAppExt, AssetPlugin, Assets, RuntimeAssetSource, load_asset_sync};
        use nara_audio::{
            AudioClip, AudioMixer, AudioPlugin, MusicClock, MusicDeck, MusicDirector,
            MusicQuantization, MusicScore, MusicStateMix, MusicStemSpec, MusicStinger,
        };
        let score = format!(
            r#"(version:1,music:Some((initial_state:"a",stems:[(name:"bed",clip:"{MATERIAL}")],segments:[(name:"loop",start_frame:0,end_frame:128)],states:[(name:"a",segment:"loop",weights:{{"bed":0.0}})],transitions:[(from:"a",to:"a")],stingers:[(name:"cue",clip:"{MATERIAL}")])))"#
        );
        fs::write(assets.join("mix.audiomix.ron"), score).unwrap();
        let report = cook_project(root, ProjectTrust::Untrusted, || false, |_| {}).unwrap();
        let archive = NpakArchive::open(&report.archive).unwrap();
        let mut app = nara_app::App::new();
        app.add_plugins((AssetPlugin, AudioPlugin::mock())).unwrap();
        app.set_asset_source(RuntimeAssetSource::from_npak_archive(archive.into()))
            .unwrap();
        let w = app.world_mut().unwrap();
        let mix = load_asset_sync::<AudioMixAsset>(w, ENTRY.parse().unwrap()).unwrap();
        let mix = w
            .resource::<Assets<AudioMixAsset>>()
            .get(mix)
            .unwrap()
            .clone();
        let def = mix.source().music.as_ref().unwrap();
        let clip = load_asset_sync::<AudioClip>(w, def.stingers[0].clip).unwrap();
        let mut score =
            MusicScore::from_definition(def, 48000, 48000, vec![MusicStinger { clip, gain: 1. }])
                .unwrap();
        score.transitions[0].quantize = MusicQuantization::Immediate;
        score.transitions[0].stinger = Some(0);
        let deck = MusicDeck::new(
            MusicClock::new(120., 4).unwrap(),
            vec![MusicStemSpec {
                name: "bed".into(),
                clip,
                initial_weight: 0.,
            }],
            vec![MusicStateMix::new("a", [0.])],
        )
        .unwrap();
        let mut director = MusicDirector::new(deck, score, 48000).unwrap();
        let mut mixer = AudioMixer::mock().unwrap();
        mixer.apply_mix(&mix).unwrap();
        director
            .start(&mut mixer, w.resource::<Assets<AudioClip>>())
            .unwrap();
        director.request(0).unwrap();
        let mut pcm = [0.; 2048];
        mixer.render_mock_pcm(&mut pcm);
        assert_eq!(director.stinger_starts(), 1);
        assert!(pcm.iter().any(|v| v.abs() > 1e-6));
    }
    let owner = AssetProductRef::primary(ENTRY.parse().unwrap());
    for id in [PNG, ENTRY] {
        let mix = AudioMixAsset::from_ron(&source(id, "Stem")).unwrap();
        let bytes = mix.encode_cooked().unwrap();
        let deps = mix.audio_dependencies();
        assert_eq!(deps.len(), 1);
        let validate = |deps: &[_]| {
            crate::external_importer::response::admit_payload(
                owner,
                NpakEntryKind::AudioMix,
                &bytes,
                deps,
            )
        };
        assert!(validate(&[]).is_err());
        assert_eq!(validate(&deps).is_ok(), id != ENTRY);
    }
}
#[test]
fn namx_malformed_external_and_cached_products_use_the_authoring_compiler() {
    use nara_asset::{AssetProductRef, ImportedBundle, ImporterRegistry};
    use nara_audio::AudioMixAsset;
    let owner = AssetProductRef::primary(ENTRY.parse().unwrap());
    for oversized in [false, true] {
        let src = r#"(version:1,buses:[(name:"aa",parent:"bb"),(name:"bb",parent:"master")])"#;
        let mut bytes = AudioMixAsset::from_ron(src)
            .unwrap()
            .encode_cooked()
            .unwrap();
        let bad = if oversized {
            bytes[15..17].copy_from_slice(&129u16.to_le_bytes());
            format!(
                "(version:1,buses:[{}])",
                (0..129)
                    .map(|i| format!(r#"(name:"b{i}"),"#))
                    .collect::<String>()
            )
        } else {
            let pos = bytes.windows(2).position(|w| w == b"bb").unwrap();
            bytes[pos..pos + 2].copy_from_slice(b"aa");
            src.replace("parent:\"bb\"", "parent:\"aa\"")
        };
        let error = AudioMixAsset::from_ron(&bad).unwrap_err().to_string();
        assert_eq!(
            AudioMixAsset::from_cooked(&bytes).unwrap_err().to_string(),
            error
        );
        assert!(
            crate::external_importer::response::admit_payload(
                owner,
                NpakEntryKind::AudioMix,
                &bytes,
                &[]
            )
            .unwrap_err()
            .to_string()
            .contains(&error)
        );
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let assets = root.join("assets");
        fs::create_dir(&assets).unwrap();
        fs::write(root.join("nara.toml"),format!("[project]\nname='Graph'\nversion='0.1.0'\n[delivery]\nscenes=[]\nassets=['{ENTRY}']\n")).unwrap();
        fs::write(assets.join("mix.audiomix.ron"), bad).unwrap();
        fs::write(
            assets.join("mix.audiomix.ron.meta"),
            format!(r#"(id:"{ENTRY}",importer:"nara.audio-mix",settings:())"#),
        )
        .unwrap();
        let mut injected = ImporterRegistry::new();
        injected
            .register_limited_path_independent_adapter_with_extensions(
                nara_asset::AUDIO_MIX_IMPORTER,
                "nara.audio-mix.graph.namx.v1",
                nara_audio::MAX_AUDIO_MIX_SOURCE_BYTES,
                nara_asset::AUDIO_MIX_EXTENSIONS,
                move |_, ctx| {
                    Ok(ImportedBundle::primary_only(
                        ctx.source_id(),
                        NpakEntryKind::AudioMix,
                        bytes.clone(),
                        vec![],
                    ))
                },
            )
            .unwrap();
        for reg in [injected, default_importers().unwrap()] {
            let err =
                cook_project_with_importers(root, ProjectTrust::Untrusted, reg, || false, |_| {})
                    .err()
                    .unwrap()
                    .to_string();
            assert!(err.contains(&error), "{err}");
        }
    }
}
