#[cfg(all(feature = "cook", feature = "runtime"))]
use super::fixtures::{app, ms};

#[cfg(all(feature = "cook", feature = "runtime"))]
#[test]
fn source_loader_bakes_a_graph_and_requests_its_clip() {
    use nara_asset::{
        AssetAppExt, AssetProductRef, AssetServer, Assets, NpakEntryKind, RuntimeAssetMode,
        RuntimeAssetSource, load_asset_product_sync,
        source::{MemoryAssetSource, asset_product_path},
    };

    use nara_animation::{
        PropertyAnimationClip,
        graph::{AnimationGraph, AnimationGraphPlayer},
    };

    let graph = AssetProductRef::named(SOURCE_TEST_CLIP.source_id(), "graph").unwrap();
    let mut files = MemoryAssetSource::default();
    files
        .insert(
            &asset_product_path(graph),
            format!(
                r#"AnimationGraph(root: Clip((clip: Asset("{}"))))"#,
                SOURCE_TEST_CLIP.source_id()
            )
            .into_bytes(),
        )
        .unwrap();
    files
        .insert(
            &asset_product_path(SOURCE_TEST_CLIP),
            b"PropertyAnimationClip(duration_ns: 20, tracks: [])",
        )
        .unwrap();
    let mut app = app();
    app.set_asset_source(RuntimeAssetSource::from_memory_products(
        RuntimeAssetMode::Source,
        files,
        [
            (graph, NpakEntryKind::AnimationGraph),
            (SOURCE_TEST_CLIP, NpakEntryKind::PropertyAnimation),
        ],
    ))
    .unwrap();
    let world = app.world_mut().unwrap();
    let handle = load_asset_product_sync::<AnimationGraph>(world, graph).unwrap();
    assert_eq!(
        world
            .resource::<Assets<AnimationGraph>>()
            .get(handle)
            .unwrap()
            .clip_dependencies(),
        &[SOURCE_TEST_CLIP]
    );
    world.spawn(AnimationGraphPlayer::new(handle));
    app.step_fixed(ms(10)).unwrap();
    assert!(
        app.world()
            .resource::<AssetServer>()
            .get_product_handle::<PropertyAnimationClip>(SOURCE_TEST_CLIP)
            .is_some()
    );
}

#[cfg(all(feature = "cook", feature = "runtime"))]
const SOURCE_TEST_CLIP: nara_asset::AssetProductRef = nara_asset::AssetProductRef::primary(
    match nara_core::AssetId::try_from_uuid(uuid::Uuid::from_u128(1)) {
        Ok(id) => id,
        Err(_) => panic!("fixture asset ID"),
    },
);
