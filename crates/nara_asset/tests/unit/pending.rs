use super::*;

#[test]
fn completed_worker_cannot_overwrite_a_newer_publication() {
    use std::time::{Duration, Instant};

    use nara_app::App;

    use crate::{
        AssetAppExt, AssetLoadContext, AssetLoader, Assets, NpakEntryKind, RuntimeAssetMode,
    };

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
