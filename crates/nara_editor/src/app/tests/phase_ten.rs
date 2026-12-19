use std::{
    collections::BTreeSet,
    fs,
    sync::{Mutex, mpsc},
};

use nara_editor_core::EditorSession;
use nara_scene::authoring::{SceneDocument, SceneEntity, SpriteSource};

use super::*;
use crate::workspace::DocumentTab;

fn entity(index: u128) -> EntityUuid {
    EntityUuid::try_from_uuid(uuid::Uuid::from_u128(index + 1)).unwrap()
}

fn scale_project() -> (tempfile::TempDir, Workspace) {
    let project = tempfile::tempdir().unwrap();
    fs::write(
        project.path().join("nara.toml"),
        "[project]\nname = 'Scale'\nversion = '0.1.0'\n",
    )
    .unwrap();
    let png = encode_rgba8_png(8, 8, &[127; 8 * 8 * 4]).unwrap();
    let animation = br#"(duration_ns: 1000000000,
        tracks: [(component: "nara.Transform2d", path: "rotation", keyframes: [
            (time_ns: 0, value: F32(0.0)),
            (time_ns: 1000000000, value: F32(1.0)),
        ])])"#;
    let flipbook = br#"(clips: [(name: "idle", mode: loop, frames: [
        (min: (0.0, 0.0), size: (1.0, 1.0), duration_nanos: 110000000),
    ])])"#;
    for folder in ["east", "west"] {
        let assets = project.path().join("assets").join(folder);
        fs::create_dir_all(&assets).unwrap();
        for index in 0..20 {
            for (suffix, data) in [
                ("png", png.as_slice()),
                ("anim.ron", animation.as_slice()),
                ("mat2d.ron", b"(tint: (1., 0., 0., 1.))".as_slice()),
                ("mat3d.ron", b"(roughness: 0.6)".as_slice()),
                ("flipbook.ron", flipbook.as_slice()),
            ] {
                fs::write(assets.join(format!("item-{index:02}.{suffix}")), data).unwrap();
            }
        }
    }
    let mut ws = Workspace::open(project.path(), ProjectTrust::Untrusted, None).unwrap();
    assert_eq!(ws.assets.entries().len(), 200);
    // Keep the unsaved scene outside the asset index, as in the New Scene workflow.
    let mut scene = SceneDocument::new("574fbb23-dd66-4b82-be33-000000001234".parse().unwrap());
    for index in 0..500 {
        let mut row = SceneEntity::new(entity(index), format!("Sprite {index:03}"));
        let root = index / 50 * 50;
        if index != root {
            row.parent = Some(entity(root));
        }
        row.set(&Transform2d::from_translation(Vec2::new(
            (index % 50) as f32,
            (index / 50) as f32,
        )))
        .unwrap();
        row.set(&SpriteSource::default()).unwrap();
        scene.entities.push(row);
    }
    let session = EditorSession::new(
        EditorDocument::new(scene).unwrap(),
        ws.session().registry().clone(),
    );
    let id = ws.documents.open_scene(session).unwrap();
    ws.tabs.push(DocumentTab {
        id,
        title: "Scale".into(),
        opened_asset: None,
    });
    assert!(ws.switch_tab(id));
    (project, ws)
}

fn rows<'a>(store: &'a DataStore, key: &str) -> &'a [UiValue] {
    store
        .get(store.find_path(key).unwrap())
        .unwrap()
        .as_list()
        .unwrap()
}

#[test]
fn async_thumbnail_worker_does_not_block_sync_and_cancels_stale_generations() {
    let (_project, ws) = scale_project();
    let mut store = DataStore::new();
    AssetsPanel::seed(&mut store);
    let mut panel = AssetsPanel::default();
    // Hold the worker after its first publication. Sync must return independently,
    // and a reset must reject even a result that is already waiting in the channel.
    let (started, first) = mpsc::channel();
    let (release, resume) = mpsc::channel();
    let resume = Mutex::new(Some(resume));
    panel.set_thumbnail_wake(Arc::new(move || {
        if let Some(resume) = resume.lock().unwrap().take() {
            let _ = started.send(thread::current().name().map(str::to_owned));
            let _ = resume.recv_timeout(Duration::from_secs(30));
        }
    }));
    panel.sync(&mut store, &ws, false);
    let name = first.recv_timeout(Duration::from_secs(30)).unwrap();
    assert_eq!(name.as_deref(), Some("nara-editor-thumbs"));
    assert_eq!(rows(&store, "nara.assets.tiles").len(), 200);
    let (generation, pending, cached) = panel.thumbnail_stats();
    assert_eq!((pending, cached), (128, 0));
    panel.sync(&mut store, &ws, true);
    assert_eq!(panel.thumbnail_stats(), (generation, pending, 0));
    panel.reset_project();
    assert!(panel.thumbnail_stats().0 > generation);
    release.send(()).unwrap();
    panel.flush_thumbnails(&mut store, &ws).unwrap();
    assert_eq!(panel.thumbnail_stats().2, 0);
    assert!(
        rows(&store, "nara.assets.tiles")
            .iter()
            .all(|row| row.as_object().unwrap()["dimensions"].as_str() == Some(""))
    );

    panel.sync(&mut store, &ws, false);
    panel.flush_thumbnails(&mut store, &ws).unwrap();
    let (mut generation, pending, cached) = panel.thumbnail_stats();
    assert_eq!((pending, cached), (0, 128));
    // Visit both folders to exercise all 200 sources and force real LRU eviction.
    for folder in ["east", "west"] {
        let key = rows(&store, "nara.assets.folders")
            .iter()
            .filter_map(UiValue::as_object)
            .find(|row| row["label"].as_str() == Some(folder))
            .unwrap()["id"]
            .as_u64()
            .unwrap();
        panel.set_folder_by_key(key);
        panel.sync(&mut store, &ws, false);
        panel.flush_thumbnails(&mut store, &ws).unwrap();
        let (next, pending, cached) = panel.thumbnail_stats();
        assert!(next > generation);
        generation = next;
        assert_eq!((pending, cached), (0, 128));
        let tiles = rows(&store, "nara.assets.tiles");
        assert_eq!(tiles.len(), 100);
        for row in tiles.iter().map(|tile| tile.as_object().unwrap()) {
            let path = row["path"].as_str().unwrap();
            let image = panel.thumbnail(path).unwrap();
            assert_eq!(row["dimensions"].as_str(), Some(image.caption.as_str()));
        }
    }
    panel.set_folder_by_index(0);
    panel.sync(&mut store, &ws, false);
    assert!(panel.thumbnail_stats().1 > 0);
    let worker_generation = panel.thumbnail_generation();
    drop(panel);
    assert!(worker_generation.upgrade().is_none());
}

#[test]
fn scale_500_entities_200_assets_steady_sync_is_fast_and_clean() {
    let (_project, mut ws) = scale_project();
    assert!(ws.select([entity(499)]));
    let mut hierarchy = HierarchyPanel::default();
    let mut assets = AssetsPanel::default();
    let mut inspector = InspectorPanel::default();
    let mut store = DataStore::new();
    HierarchyPanel::seed(&mut store);
    AssetsPanel::seed(&mut store);
    InspectorPanel::seed(&mut store);
    let (wake, ready) = mpsc::sync_channel(1);
    assets.set_thumbnail_wake(Arc::new(move || {
        let _ = wake.try_send(());
    }));
    assets.sync(&mut store, &ws, false);
    ready.recv_timeout(Duration::from_secs(30)).unwrap();
    assert!(assets.poll_thumbnails(&mut store, &ws));
    let (_, pending, cached) = assets.thumbnail_stats();
    assert!(cached > 0 && pending > 0);
    assert_eq!(pending + cached, 128);
    inspector.sync(&mut store, &ws, false, false);
    assert_eq!(
        get_str(&store, "nara.inspector.entity_name"),
        Some("Sprite 499")
    );
    assert_eq!(rows(&store, "nara.assets.tiles").len(), 200);
    let mut seen = BTreeSet::new();
    loop {
        hierarchy.sync(&mut store, &ws, false);
        assert_eq!(
            rows(&store, "nara.hierarchy.rows").len(),
            hierarchy.visible_order().len()
        );
        for &id in hierarchy.visible_order() {
            assert!(seen.insert(id));
        }
        if !hierarchy.turn_page(true) {
            break;
        }
    }
    assert_eq!(seen, (0..500).map(entity).collect());
    set_str(&mut store, "nara.hierarchy.query", "sPRiTe 499");
    hierarchy.sync(&mut store, &ws, false);
    assert_eq!(hierarchy.visible_order(), &[entity(499)]);
    set_str(&mut store, "nara.assets.query", "ITEM-17");
    assets.sync(&mut store, &ws, false);
    assert_eq!(rows(&store, "nara.assets.tiles").len(), 10);
    set_str(&mut store, "nara.hierarchy.query", "");
    set_str(&mut store, "nara.assets.query", "");
    hierarchy.sync(&mut store, &ws, false);
    assets.sync(&mut store, &ws, false);
    assets.flush_thumbnails(&mut store, &ws).unwrap();
    let counts = (hierarchy.rebuilds, assets.rebuilds, inspector.rebuilds);
    let stats = assets.thumbnail_stats();
    let started = Instant::now();
    for _ in 0..20 {
        hierarchy.sync(&mut store, &ws, false);
        assets.sync(&mut store, &ws, false);
        assert!(!assets.poll_thumbnails(&mut store, &ws));
        inspector.sync(&mut store, &ws, false, false);
    }
    let elapsed = started.elapsed();
    assert_eq!(
        (hierarchy.rebuilds, assets.rebuilds, inspector.rebuilds),
        counts
    );
    assert_eq!(assets.thumbnail_stats(), stats);
    assert_eq!(hierarchy.visible_order().len(), 200);
    assert_eq!(rows(&store, "nara.assets.tiles").len(), 200);
    assert!(
        elapsed < Duration::from_secs(10),
        "20 idle syncs took {elapsed:?}"
    );
}
