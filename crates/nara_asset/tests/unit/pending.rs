use super::*;
use crate::{AssetLoadContext, AssetLoader};
struct Bytes;
impl AssetLoader for Bytes {
    type Asset = Vec<u8>;
    type Error = std::convert::Infallible;

    fn cooked_kind(&self) -> Option<NpakEntryKind> {
        None
    }

    fn load(&self, bytes: &[u8], _: &mut AssetLoadContext<'_>) -> Result<Vec<u8>, Self::Error> {
        Ok(bytes.to_vec())
    }
}

#[test]
fn completed_worker_cannot_overwrite_a_newer_publication() {
    use std::time::{Duration, Instant};

    use nara_app::App;

    use crate::{AssetAppExt, Assets, RuntimeAssetMode};

    let id = "0193a100-1111-7000-8000-000000000009".parse().unwrap();
    let mut bytes = crate::source::MemoryAssetSource::new();
    bytes
        .insert(&crate::source::asset_id_path(id), b"previous")
        .unwrap();
    let mut app = App::new();
    app.add_plugin(crate::AssetPlugin).unwrap();
    app.set_asset_source(RuntimeAssetSource::from_memory(
        RuntimeAssetMode::Cooked,
        bytes,
    ))
    .unwrap();
    app.register_asset_loader(Bytes).unwrap();
    let handle = app
        .world_mut()
        .unwrap()
        .resource_mut::<AssetServer>()
        .load_id::<Vec<u8>>(id)
        .unwrap();
    app.update_with_delta(Duration::ZERO).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !app.world().resource::<PendingLoads>().loads[&handle.id()]
        .task
        .is_finished()
    {
        assert!(Instant::now() < deadline, "the asset worker did not finish");
        std::thread::yield_now();
    }
    crate::plugin::publish_asset(app.world_mut().unwrap(), handle, b"new".to_vec()).unwrap();
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(
        app.world()
            .resource::<Assets<Vec<u8>>>()
            .get(handle)
            .unwrap(),
        b"new"
    );
}

#[test]
fn direct_edits_win_over_in_flight_decodes() {
    use crate::{AssetAppExt, AssetLoadContext, AssetLoader, RuntimeAssetMode};
    struct Byte;
    impl AssetLoader for Byte {
        type Asset = u8;
        type Error = std::convert::Infallible;
        fn cooked_kind(&self) -> Option<NpakEntryKind> {
            None
        }
        fn load(&self, bytes: &[u8], _: &mut AssetLoadContext<'_>) -> Result<u8, Self::Error> {
            Ok(bytes[0])
        }
    }
    for edit in 0..5 {
        let id = "0193a100-1111-7000-8000-000000000009".parse().unwrap();
        let mut bytes = crate::source::MemoryAssetSource::new();
        bytes
            .insert(&crate::source::asset_id_path(id), [99])
            .unwrap();
        let mut app = nara_app::App::new();
        app.add_plugin(crate::AssetPlugin).unwrap();
        app.set_asset_source(RuntimeAssetSource::from_memory(
            RuntimeAssetMode::Cooked,
            bytes,
        ))
        .unwrap();
        app.register_asset_loader(Byte).unwrap();
        let world = app.world_mut().unwrap();
        let handle = world
            .resource_mut::<AssetServer>()
            .load_id::<u8>(id)
            .unwrap();
        if matches!(edit, 1 | 2) {
            world.resource_mut::<Assets<u8>>().insert(handle, 1);
        }
        super::super::publish_loads(world);
        assert!(contains(world, handle.id()));
        let mut assets = world.resource_mut::<Assets<u8>>();
        match edit {
            0 => {
                assets.insert(handle, 8);
            }
            1 => *assets.get_mut(handle).unwrap() = 8,
            2 => {
                assets.remove(handle);
            }
            _ => {
                for value in 0..(edit - 2) {
                    assets.insert(handle, value);
                    assert_eq!(assets.remove(handle), Some(value));
                }
            }
        }
        publish_ready(world);
        assert!(!contains(world, handle.id()));
        assert_eq!(
            world.resource::<Assets<u8>>().get(handle).copied(),
            (edit < 2).then_some(8)
        );
        assert!(world.resource::<AssetStates>().state(handle.id()).is_none());
    }
}

#[test]
fn refresh_discards_completed_worker_then_reads_current_bytes() {
    use crate::{AssetAppExt, RuntimeAssetMode};
    use std::sync::{
        Arc,
        atomic::{AtomicU8, Ordering},
    };
    struct Mutable(Arc<AtomicU8>);
    impl crate::RuntimeAssetBackend for Mutable {
        fn mode(&self) -> RuntimeAssetMode {
            RuntimeAssetMode::Source
        }
        fn read_asset(
            &self,
            _: AssetId,
            _: Option<NpakEntryKind>,
        ) -> Result<Vec<u8>, AssetLoadError> {
            Ok(vec![self.0.load(Ordering::SeqCst)])
        }
    }
    let value = Arc::new(AtomicU8::new(b'A'));
    let mut app = nara_app::App::new();
    app.add_plugin(crate::AssetPlugin)
        .unwrap()
        .set_asset_source(RuntimeAssetSource::new(Mutable(value.clone())))
        .unwrap()
        .register_asset_loader(Bytes)
        .unwrap();
    let world = app.world_mut().unwrap();
    let key = AssetProductRef::primary("0193a100-1111-7000-8000-000000000009".parse().unwrap());
    world
        .resource_mut::<AssetServer>()
        .set_io_limits(crate::IoLimits {
            max_in_flight_reads: 1,
            ..Default::default()
        });
    let handle = world
        .resource_mut::<AssetServer>()
        .load_product::<Vec<u8>>(key)
        .unwrap();
    super::super::publish_loads(world);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while !world.resource::<PendingLoads>().loads[&handle.id()]
        .task
        .is_finished()
    {
        assert!(std::time::Instant::now() < deadline);
        std::thread::yield_now();
    }
    value.store(b'B', Ordering::SeqCst);
    assert_eq!(
        crate::reload_asset_product_sync::<Vec<u8>>(world, key).unwrap(),
        handle
    );
    assert_eq!(
        world.resource::<Assets<Vec<u8>>>().get(handle).unwrap(),
        b"B"
    );
    assert_eq!(
        world
            .resource::<AssetServer>()
            .io_scheduler_stats()
            .in_flight_reads,
        0
    );
}

#[test]
fn publishing_never_waits_for_a_pending_worker() {
    use crate::{AssetAppExt, RuntimeAssetMode};
    let mut app = nara_app::App::new();
    let id = "0193a100-1111-7000-8000-000000000009".parse().unwrap();
    let mut bytes = crate::source::MemoryAssetSource::new();
    bytes
        .insert(&crate::source::asset_id_path(id), b"current")
        .unwrap();
    app.add_plugin(crate::AssetPlugin)
        .unwrap()
        .set_asset_source(RuntimeAssetSource::from_memory(
            RuntimeAssetMode::Cooked,
            bytes,
        ))
        .unwrap()
        .register_asset_loader(Bytes)
        .unwrap();
    let world = app.world_mut().unwrap();
    let key = AssetProductRef::primary(id);
    let handle = world
        .resource_mut::<AssetServer>()
        .load_product::<Vec<u8>>(key)
        .unwrap();
    super::super::publish_loads(world);
    let mut load = world
        .resource_mut::<PendingLoads>()
        .loads
        .remove(&handle.id())
        .unwrap();
    let (release, gate) = std::sync::mpsc::channel();
    let task = load.task;
    load.task = io_pool().spawn(async move {
        gate.recv_timeout(std::time::Duration::from_secs(15))
            .unwrap();
        task.await
    });
    // Bypass the is_finished prefilter to exercise the poll/reinsert step itself.
    publish_one(world, load);
    assert!(contains(world, handle.id()));
    assert_eq!(
        world
            .resource::<AssetStates>()
            .state(handle.id())
            .unwrap()
            .load_state(),
        &LoadState::Loading
    );
    let load = world
        .resource_mut::<PendingLoads>()
        .loads
        .remove(&handle.id())
        .unwrap();
    release.send(()).unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    while !load.task.is_finished() {
        assert!(std::time::Instant::now() < deadline);
        std::thread::yield_now();
    }
    publish_one(world, load);
    assert!(!contains(world, handle.id()));
    assert_eq!(
        world.resource::<Assets<Vec<u8>>>().get(handle).unwrap(),
        b"current"
    );
    let version = world
        .resource::<AssetStates>()
        .version(handle.id())
        .unwrap();
    assert_eq!(version.raw(), 1);
    publish_ready(world);
    assert_eq!(
        world.resource::<AssetStates>().version(handle.id()),
        Some(version)
    );
}
