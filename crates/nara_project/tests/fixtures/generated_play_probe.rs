use std::{
    error::Error,
    fs,
    path::Path,
    thread,
    time::{Duration, Instant},
};

use nara::{
    asset::{
        AssetHandleId, AssetPath, AssetProductRef, AssetServer, AssetStates, Assets, LoadState,
        RuntimeAssetMode, RuntimeAssetSource, load_dependency_sync,
    },
    core::vfs::write_atomic,
    prelude::{App, AssetId, SceneAsset},
};

pub fn run(mut app: App, entry_id: AssetId, snapshot: bool) -> Result<(), Box<dyn Error>> {
    let project = Path::new(env!("CARGO_MANIFEST_DIR"));
    let source = app.world().resource::<RuntimeAssetSource>().clone();
    let backend = source.backend();
    let entry = AssetProductRef::primary(entry_id);
    let scene = app
        .world()
        .resource::<AssetServer>()
        .get_product_handle::<SceneAsset>(entry)
        .ok_or("Play did not load the entry scene")?;
    let installed_scene = |app: &App| {
        app.world()
            .resource::<Assets<SceneAsset>>()
            .get(scene)
            .unwrap()
            .clone()
    };
    let initial_scene = installed_scene(&app);
    assert_eq!(
        backend.read_product(entry, None)?.mode,
        RuntimeAssetMode::Cooked,
        "the generated game must mount the cooked preview of its authored entry scene"
    );
    let snapshot_label = b"Snapshot-only entry scene";
    assert_eq!(
        contains(initial_scene.bytes(), snapshot_label),
        snapshot,
        "Play mounted the wrong entry scene"
    );

    let mut products = Vec::new();
    for edit in fs::read_dir(project.join("edits"))? {
        let edit = edit?;
        let name = edit
            .file_name()
            .into_string()
            .map_err(|_| "non-UTF-8 fixture name")?;
        let id = backend
            .resolve_path(&AssetPath::new(&name)?)
            .ok_or_else(|| format!("missing asset {name}"))?;
        let reference = AssetProductRef::primary(id);
        assert_eq!(
            backend.read_product(reference, None)?.mode,
            RuntimeAssetMode::Cooked,
            "{name}"
        );
        let handle = if reference == entry {
            scene.id()
        } else {
            load_dependency_sync(app.world_mut()?, id)?
        };
        let expected = if snapshot && reference == entry { 1 } else { 2 };
        assert_eq!(revision(&app, handle), Some(1), "{name}");
        products.push((name, edit.path(), handle, expected));
    }
    assert_eq!(products.len(), 7);
    for (name, path, _, _) in &products {
        write_atomic(&project.join("assets").join(name), &fs::read(path)?)?;
    }

    let mut delay = Duration::from_millis(1);
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        app.update_with_delta(Duration::ZERO)?;
        let pending: Vec<_> = products
            .iter()
            .filter(|(_, _, handle, expected)| revision(&app, *handle) != Some(*expected))
            .map(|(name, ..)| name)
            .collect();
        if pending.is_empty() {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "generated Play did not publish the expected revisions for {pending:?}: {:?}",
            app.world().resource::<AssetStates>()
        );
        thread::park_timeout(delay.min(deadline.saturating_duration_since(Instant::now())));
        delay = Duration::from_millis(2);
    }
    let current_scene = installed_scene(&app);
    if snapshot {
        assert_eq!(current_scene.bytes(), initial_scene.bytes());
        assert_eq!(
            backend.read_product(entry, None)?.bytes,
            initial_scene.bytes()
        );
    } else {
        assert!(contains(current_scene.bytes(), b"Revised entry scene"));
    }
    println!("generated Play verified all seven products (snapshot={snapshot})");
    Ok(())
}

fn revision(app: &App, handle: AssetHandleId) -> Option<u64> {
    let state = app.world().resource::<AssetStates>().state(handle)?;
    matches!(state.load_state(), LoadState::Loaded).then_some(state.version().raw())
}

fn contains(bytes: &[u8], label: &[u8]) -> bool {
    bytes.windows(label.len()).any(|window| window == label)
}
