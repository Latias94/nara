use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use nara_app::App;
use nara_asset::{
    AssetAppExt, AssetError, AssetLoadContext, AssetLoadError, AssetLoader, AssetServer,
    AssetStates, Assets, NpakEntryKind, RuntimeAssetBackend, RuntimeAssetMode, RuntimeAssetPayload,
    RuntimeAssetSource, add_asset, load_asset_product_sync,
    source::{MemoryAssetSource, asset_product_path},
};
use nara_core::{AssetId, Vec3};

use super::{
    AnimationGraphError, AssetProductRef, CLIP, ClipNode, GraphNode, LayerMode, Machine, Node,
    PropertyPlaybackMode, State, Uuid, Weight, Writer, clip_wire,
};
use crate::{
    AnimationPlugin, PropertyAnimationClip,
    graph::{
        AnimationGraph, AnimationGraphPlayer,
        fixtures::{app, ms, player, pose, translation},
    },
};
use nara_scene::spatial::Transform3d;

fn wait_for(app: &mut App, ready: impl Fn(&App) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !ready(app) {
        assert!(Instant::now() < deadline, "asset was not published");
        app.update_with_delta(Duration::ZERO).unwrap();
        std::thread::yield_now();
    }
}

#[cfg(all(feature = "cook", any(unix, windows)))]
#[test]
fn project_directory_loads_animgraph_sidecar_through_the_first_pose_and_bounds_source_reads() {
    use crate::graph::{AnimationGraphAssetLoader, MAX_ANIMATION_GRAPH_SOURCE_BYTES};
    use nara_asset::{
        ANIMATION_GRAPH_IMPORTER, PROPERTY_ANIMATION_IMPORTER, SegmentCancellation,
        prepare_asset_product,
    };
    use std::{
        fs,
        pin::pin,
        task::{Context, Poll, Waker},
    };

    let graph_ref = AssetProductRef::primary(AssetId::try_from_uuid(Uuid::from_u128(20)).unwrap());
    let temp = tempfile::tempdir().unwrap();
    let assets = temp.path().join("assets");
    fs::create_dir(&assets).unwrap();
    let graph_src = assets.join("walk.animgraph.ron");
    fs::write(
        &graph_src,
        format!(
            r#"AnimationGraph(root: Clip((clip: Asset("{}"))))"#,
            CLIP.source_id()
        ),
    )
    .unwrap();
    fs::write(
        assets.join("walk.anim.ron"),
        r#"PropertyAnimationClip(duration_ns: 200000000,
        tracks: [(component: "nara.Transform3d", path: "translation",
            keyframes: [(time_ns: 0, value: Vec3((4.0, 2.0, 1.0)))])])"#,
    )
    .unwrap();
    for (path, reference, importer) in [
        (
            "walk.animgraph.ron.meta",
            graph_ref,
            ANIMATION_GRAPH_IMPORTER,
        ),
        ("walk.anim.ron.meta", CLIP, PROPERTY_ANIMATION_IMPORTER),
    ] {
        fs::write(
            assets.join(path),
            format!(
                r#"(id: "{}", importer: "{importer}", settings: ())"#,
                reference.source_id()
            ),
        )
        .unwrap();
    }
    let source = RuntimeAssetSource::from_project_dir(temp.path(), "assets").unwrap();
    let mut app = app();
    app.set_asset_source(source.clone()).unwrap();
    let handle = app
        .world_mut()
        .unwrap()
        .resource_mut::<AssetServer>()
        .load_path::<AnimationGraph>("walk.animgraph.ron")
        .unwrap();
    wait_for(&mut app, |app| {
        app.world()
            .resource::<Assets<AnimationGraph>>()
            .get(handle)
            .is_some()
    });
    let entity = app
        .world_mut()
        .unwrap()
        .spawn((Transform3d::IDENTITY, AnimationGraphPlayer::new(handle)))
        .id();
    app.step_fixed(ms(10)).unwrap();
    let clip = app
        .world()
        .resource::<AssetServer>()
        .get_product_handle::<PropertyAnimationClip>(CLIP)
        .unwrap();
    wait_for(&mut app, |app| {
        app.world()
            .resource::<Assets<PropertyAnimationClip>>()
            .get(clip)
            .is_some()
    });
    app.step_fixed(ms(10)).unwrap();
    assert_eq!(pose(&app, entity).translation, Vec3::new(4.0, 2.0, 1.0));

    fs::OpenOptions::new()
        .write(true)
        .open(&graph_src)
        .unwrap()
        .set_len((MAX_ANIMATION_GRAPH_SOURCE_BYTES + 1) as u64)
        .unwrap();
    assert!(
        matches!(prepare_asset_product(&source, graph_ref, &AnimationGraphAssetLoader),
        Err(AssetLoadError::Read { source, .. }) if source.kind() == std::io::ErrorKind::FileTooLarge)
    );
    let server = app.world().resource::<AssetServer>();
    let mut prefetch = pin!(server.prefetch_product(graph_ref, SegmentCancellation::default()));
    assert!(matches!(
        prefetch.as_mut().poll(&mut Context::from_waker(Waker::noop())),
        Poll::Ready(Err(AssetLoadError::Read { source, .. }))
            if source.kind() == std::io::ErrorKind::FileTooLarge
    ));
}

#[derive(Default)]
struct Counts {
    checks: AtomicUsize,
    reads: AtomicUsize,
}

struct ObservedSource(RuntimeAssetSource, Arc<Counts>);

impl RuntimeAssetBackend for ObservedSource {
    fn mode(&self) -> RuntimeAssetMode {
        RuntimeAssetMode::Cooked
    }

    fn read_asset(
        &self,
        id: AssetId,
        expected: Option<NpakEntryKind>,
    ) -> Result<Vec<u8>, AssetLoadError> {
        self.0.backend().read_asset(id, expected)
    }

    fn product_kind(
        &self,
        reference: AssetProductRef,
    ) -> Result<Option<NpakEntryKind>, AssetLoadError> {
        self.1.checks.fetch_add(1, Ordering::Relaxed);
        self.0.backend().product_kind(reference)
    }

    fn read_product(
        &self,
        reference: AssetProductRef,
        expected: Option<NpakEntryKind>,
    ) -> Result<RuntimeAssetPayload, AssetLoadError> {
        self.1.reads.fetch_add(1, Ordering::Relaxed);
        self.0.backend().read_product(reference, expected)
    }
}

fn moving_clip_wire() -> Vec<u8> {
    PropertyAnimationClip::new(
        ms(1000),
        PropertyPlaybackMode::Once,
        vec![translation(None, [(0, Vec3::X), (1000, 101.0 * Vec3::X)])],
        vec![],
    )
    .unwrap()
    .encode_cooked()
    .unwrap()
}

fn observed_mount(
    clip: AssetProductRef,
    other: Option<(AssetProductRef, NpakEntryKind)>,
) -> (RuntimeAssetSource, Arc<Counts>) {
    let mut files = MemoryAssetSource::default();
    files
        .insert(&asset_product_path(clip), moving_clip_wire())
        .unwrap();
    let kinds = [(clip, NpakEntryKind::PropertyAnimation)]
        .into_iter()
        .chain(other);
    let backend = RuntimeAssetSource::from_memory_products(RuntimeAssetMode::Cooked, files, kinds);
    let counts = Arc::new(Counts::default());
    (
        RuntimeAssetSource::new(ObservedSource(backend, counts.clone())),
        counts,
    )
}

#[test]
fn unindexed_memory_source_loads_a_cooked_graph_and_samples_its_clip() {
    let graph_ref = AssetProductRef::primary(AssetId::try_from_uuid(Uuid::from_u128(20)).unwrap());
    let mut files = MemoryAssetSource::default();
    files
        .insert(&asset_product_path(graph_ref), clip_wire(CLIP))
        .unwrap();
    files
        .insert(&asset_product_path(CLIP), moving_clip_wire())
        .unwrap();
    let mut app = app();
    app.set_asset_source(RuntimeAssetSource::from_memory(
        RuntimeAssetMode::Cooked,
        files,
    ))
    .unwrap();
    let world = app.world_mut().unwrap();
    let graph = load_asset_product_sync::<AnimationGraph>(world, graph_ref).unwrap();
    let entity = world
        .spawn((Transform3d::IDENTITY, AnimationGraphPlayer::new(graph)))
        .id();
    app.step_fixed(ms(10)).unwrap();
    let clip = app
        .world()
        .resource::<AssetServer>()
        .get_product_handle::<PropertyAnimationClip>(CLIP)
        .unwrap();
    wait_for(&mut app, |app| {
        app.world()
            .resource::<Assets<PropertyAnimationClip>>()
            .get(clip)
            .is_some()
    });
    app.step_fixed(ms(10)).unwrap();
    assert_eq!(pose(&app, entity).translation.x, 2.0);
    assert!(player(&app, entity).error().is_none());
}

#[test]
fn evicted_exact_clip_link_retries_once_and_reuses_its_handle_across_mounts() {
    let mut app = app();
    let clip = AssetProductRef::named(CLIP.source_id(), "Run").unwrap();
    let (source, counts) = observed_mount(clip, None);
    app.set_asset_source(source).unwrap();
    let world = app.world_mut().unwrap();
    let graph = add_asset(
        world,
        AnimationGraph::from_cooked(&clip_wire(clip)).unwrap(),
    )
    .unwrap();
    let entity = world
        .spawn((Transform3d::IDENTITY, AnimationGraphPlayer::new(graph)))
        .id();
    app.step_fixed(ms(10)).unwrap();
    let handle = app
        .world()
        .resource::<AssetServer>()
        .get_product_handle::<PropertyAnimationClip>(clip)
        .unwrap();
    let resident = |app: &App| {
        app.world()
            .resource::<Assets<PropertyAnimationClip>>()
            .get(handle)
            .is_some()
    };
    wait_for(&mut app, resident);
    app.step_fixed(ms(10)).unwrap();
    assert_eq!(pose(&app, entity).translation.x, 2.0);

    for remount in [false, true] {
        let held_pose = pose(&app, entity).translation.x;
        app.world_mut()
            .unwrap()
            .resource_mut::<Assets<PropertyAnimationClip>>()
            .remove(handle)
            .unwrap();
        let counts = if remount {
            let (source, counts) = observed_mount(clip, None);
            app.set_asset_source(source).unwrap();
            counts
        } else {
            counts.clone()
        };
        let previous_reads = counts.reads.load(Ordering::Relaxed);
        let previous_checks = counts.checks.load(Ordering::Relaxed);
        let mut samples = 0;
        for _ in 0..3 {
            app.step_fixed(ms(10)).unwrap();
            // An exact step now polls publications before sampling. Keep holding the old pose
            // until the asset arrives, then restart the linked clip from its first tick.
            let expected = if resident(&app) {
                samples += 1;
                1.0 + samples as f32
            } else {
                held_pose
            };
            assert_eq!(pose(&app, entity).translation.x, expected);
        }
        assert_eq!(counts.checks.load(Ordering::Relaxed), previous_checks + 1);
        wait_for(&mut app, resident);
        assert_eq!(counts.reads.load(Ordering::Relaxed), previous_reads + 1);
        app.step_fixed(ms(10)).unwrap();
        assert_eq!(
            app.world()
                .resource::<AssetServer>()
                .get_product_handle::<PropertyAnimationClip>(clip),
            Some(handle)
        );
        assert_eq!(pose(&app, entity).translation.x, 2.0 + samples as f32);
    }
}

#[test]
fn both_players_recover_cold_products_on_the_same_mount_and_clock() {
    use crate::AnimationPlayer;
    use nara_app::SimClock;
    use nara_asset::{AssetPlugin, LoadState};
    use nara_scene::{components::AnimationSource, spatial::Spatial3dPlugin};

    let dependency = AssetProductRef::named(CLIP.source_id(), "clip-data").unwrap();
    struct ColdClip {
        cold: Arc<AtomicUsize>,
        reads: Arc<AtomicUsize>,
        dependency: AssetProductRef,
    }
    impl RuntimeAssetBackend for ColdClip {
        fn mode(&self) -> RuntimeAssetMode {
            RuntimeAssetMode::Cooked
        }

        fn read_asset(
            &self,
            id: AssetId,
            kind: Option<NpakEntryKind>,
        ) -> Result<Vec<u8>, AssetLoadError> {
            self.read_product(AssetProductRef::primary(id), kind)
                .map(|product| product.bytes)
        }

        fn read_product(
            &self,
            reference: AssetProductRef,
            kind: Option<NpakEntryKind>,
        ) -> Result<RuntimeAssetPayload, AssetLoadError> {
            if reference == CLIP {
                self.reads.fetch_add(1, Ordering::Relaxed);
            }
            self.probe_resident(reference, kind)?;
            Ok(RuntimeAssetPayload::new(
                if reference == CLIP {
                    moving_clip_wire()
                } else {
                    vec![1]
                },
                self.mode(),
            ))
        }

        fn kind(&self, id: AssetId) -> Result<Option<NpakEntryKind>, AssetLoadError> {
            Ok((id == CLIP.source_id()).then_some(NpakEntryKind::PropertyAnimation))
        }

        fn probe_resident(
            &self,
            reference: AssetProductRef,
            _: Option<NpakEntryKind>,
        ) -> Result<(), AssetLoadError> {
            match (self.cold.load(Ordering::Acquire), reference) {
                (1, CLIP) => Err(AssetLoadError::NotResident { reference }),
                (2, product) if product == self.dependency => {
                    Err(AssetLoadError::NotResident { reference })
                }
                (_, product) if product == CLIP || product == self.dependency => Ok(()),
                _ => Err(AssetLoadError::NotFound { reference }),
            }
        }
    }

    struct ClipLoader(AssetProductRef);
    impl AssetLoader for ClipLoader {
        type Asset = PropertyAnimationClip;
        type Error = AssetLoadError;

        fn cooked_kind(&self) -> Option<NpakEntryKind> {
            Some(NpakEntryKind::PropertyAnimation)
        }

        fn load(
            &self,
            bytes: &[u8],
            context: &mut AssetLoadContext<'_>,
        ) -> Result<Self::Asset, AssetLoadError> {
            context.read_product_dependency(self.0, None)?;
            PropertyAnimationClip::from_cooked(bytes)
                .map_err(|error| std::io::Error::other(error).into())
        }
    }

    for clock in [SimClock::Fixed, SimClock::Virtual] {
        let cold = Arc::new(AtomicUsize::new(1));
        let reads = Arc::new(AtomicUsize::new(0));
        let mut app = App::new();
        app.add_plugins((AssetPlugin, Spatial3dPlugin))
            .unwrap()
            .register_asset_loader(ClipLoader(dependency))
            .unwrap()
            .add_plugin(AnimationPlugin)
            .unwrap()
            .set_asset_source(RuntimeAssetSource::new(ColdClip {
                cold: cold.clone(),
                reads: reads.clone(),
                dependency,
            }))
            .unwrap();
        let world = app.world_mut().unwrap();
        let handle = world
            .resource_mut::<AssetServer>()
            .reserve_product::<PropertyAnimationClip>(CLIP)
            .unwrap();
        let mount = world.resource::<AssetServer>().runtime_source_generation();
        let graph = add_asset(
            world,
            AnimationGraph::from_cooked(&clip_wire(CLIP)).unwrap(),
        )
        .unwrap();
        let mut graph_player = AnimationGraphPlayer::new(graph);
        graph_player.clock = clock;
        let graph_entity = world.spawn((Transform3d::IDENTITY, graph_player)).id();
        let mut player = AnimationPlayer::new(handle);
        player.clock = clock;
        let clip_entity = world
            .spawn((
                Transform3d::IDENTITY,
                AnimationSource {
                    clip: CLIP.source_id(),
                },
                player,
            ))
            .id();
        let step = |app: &mut App| match clock {
            SimClock::Fixed => app.step_fixed(ms(10)).unwrap(),
            _ => app.update_with_delta(ms(10)).unwrap(),
        };
        let drive = |app: &mut App, ready: &dyn Fn(&App) -> bool| {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !ready(app) {
                assert!(Instant::now() < deadline);
                step(app);
                std::thread::yield_now();
            }
        };
        let poses = |app: &App| {
            [
                pose(app, graph_entity).translation.x,
                pose(app, clip_entity).translation.x,
            ]
        };

        for (index, (blocked, deferred)) in [(1, CLIP), (1, CLIP), (2, dependency)]
            .into_iter()
            .enumerate()
        {
            let held = poses(&app);
            cold.store(blocked, Ordering::Release);
            if index > 0 {
                app.world_mut()
                    .unwrap()
                    .resource_mut::<Assets<PropertyAnimationClip>>()
                    .remove(handle)
                    .unwrap();
            }
            drive(&mut app, &|app| {
                app.world()
                    .resource::<AssetStates>()
                    .state(handle.id())
                    .is_some_and(|state| {
                        state.load_state()
                            == &LoadState::NotResident {
                                reference: deferred,
                            }
                    })
            });
            for _ in 0..3 {
                step(&mut app);
                assert_eq!(poses(&app), held);
            }
            assert_eq!(reads.load(Ordering::Relaxed), index * 2 + 1);
            cold.store(0, Ordering::Release);
            drive(&mut app, &|app| {
                app.world()
                    .resource::<Assets<PropertyAnimationClip>>()
                    .get(handle)
                    .is_some()
            });
            step(&mut app);
            assert_ne!(poses(&app)[0], held[0]);
            assert_ne!(poses(&app)[1], held[1]);
            assert_eq!(reads.load(Ordering::Relaxed), index * 2 + 2);
            assert_eq!(
                app.world()
                    .resource::<AssetServer>()
                    .runtime_source_generation(),
                mount
            );
            for _ in 0..4 {
                step(&mut app);
            }
        }
    }
}

fn two_clip_graph(later: AssetProductRef, root: GraphNode) -> AnimationGraph {
    let mut writer = Writer(b"NAGR\x01\x00\x00\x00".to_vec());
    writer.index(2);
    writer.0.extend(CLIP.to_bytes());
    writer.0.extend(later.to_bytes());
    writer.index(0);
    writer.index(3);
    writer.node(&Node::Clip(ClipNode::new(0))).unwrap();
    writer.node(&Node::Clip(ClipNode::new(1))).unwrap();
    writer.node(&root).unwrap();
    AnimationGraph::from_cooked(&writer.0).unwrap()
}

#[test]
fn resolving_an_invalid_dependency_batch_neither_claims_nor_queues_an_earlier_link() {
    let mut app = app();
    let later = AssetProductRef::primary(AssetId::try_from_uuid(Uuid::from_u128(4)).unwrap());
    let (source, counts) = observed_mount(CLIP, Some((later, NpakEntryKind::Image)));
    app.set_asset_source(source).unwrap();
    let graph = two_clip_graph(
        later,
        Node::Layer {
            base: 0,
            layer: 1,
            mask: None,
            mode: LayerMode::Override,
            weight: Weight::Constant(0.0),
        },
    );
    let world = app.world_mut().unwrap();
    let graph = add_asset(world, graph).unwrap();
    let entity = world.spawn(AnimationGraphPlayer::new(graph)).id();
    for _ in 0..3 {
        app.step_fixed(ms(10)).unwrap();
        assert!(
            matches!(player(&app, entity).error(), Some(AnimationGraphError::ClipDependency { reference, .. }) if *reference == later)
        );
    }
    assert_eq!(counts.checks.load(Ordering::Relaxed), 2);
    app.update_with_delta(Duration::ZERO).unwrap();
    assert_eq!(counts.reads.load(Ordering::Relaxed), 0);
    assert!(
        app.world()
            .resource::<AssetServer>()
            .get_product_handle::<PropertyAnimationClip>(CLIP)
            .is_none()
    );

    let (source, _) = observed_mount(CLIP, Some((later, NpakEntryKind::PropertyAnimation)));
    app.set_asset_source(source).unwrap();
    app.step_fixed(ms(10)).unwrap();
    assert!(
        app.world()
            .resource::<AssetServer>()
            .get_product_handle::<PropertyAnimationClip>(CLIP)
            .is_some()
    );
}

#[test]
fn an_evicted_inactive_clip_missing_from_the_new_mount_does_not_pause_playback() {
    let unused = AssetProductRef::primary(AssetId::try_from_uuid(Uuid::from_u128(4)).unwrap());
    let mount = |clips: &[AssetProductRef]| {
        let mut files = MemoryAssetSource::default();
        for &clip in clips {
            files
                .insert(&asset_product_path(clip), moving_clip_wire())
                .unwrap();
        }
        RuntimeAssetSource::from_memory_products(
            RuntimeAssetMode::Cooked,
            files,
            clips
                .iter()
                .map(|&clip| (clip, NpakEntryKind::PropertyAnimation)),
        )
    };
    let mut app = app();
    app.set_asset_source(mount(&[CLIP, unused])).unwrap();
    let world = app.world_mut().unwrap();
    load_asset_product_sync::<PropertyAnimationClip>(world, CLIP).unwrap();
    let unused_handle = load_asset_product_sync::<PropertyAnimationClip>(world, unused).unwrap();
    let graph = two_clip_graph(
        unused,
        Node::Machine(Machine {
            states: [("run", 0), ("idle", 1)]
                .into_iter()
                .map(|(name, node)| State {
                    name: name.into(),
                    node,
                    on_enter: vec![],
                    on_exit: vec![],
                })
                .collect(),
            initial: 0,
            aliases: vec![],
            transitions: vec![],
        }),
    );
    let graph = add_asset(world, graph).unwrap();
    let entity = world
        .spawn((Transform3d::IDENTITY, AnimationGraphPlayer::new(graph)))
        .id();
    app.step_fixed(ms(10)).unwrap();
    assert_eq!(pose(&app, entity).translation.x, 2.0);

    app.world_mut()
        .unwrap()
        .resource_mut::<Assets<PropertyAnimationClip>>()
        .remove(unused_handle)
        .unwrap();
    app.set_asset_source(mount(&[CLIP])).unwrap();
    for tick in 2..=3 {
        app.step_fixed(ms(10)).unwrap();
        assert_eq!(pose(&app, entity).translation.x, 1.0 + tick as f32);
        let player = player(&app, entity);
        assert_eq!(player.current_state(), Some("run"));
        assert_eq!(player.state_elapsed(), Some(ms(10 * tick)));
        assert!(
            matches!(player.error(), Some(AnimationGraphError::ClipDependency {
            reference, source: AssetError::UnknownRuntimeProductKind(missing),
        }) if *reference == unused && *missing == unused)
        );
    }
}

#[test]
fn animation_plugin_keeps_an_application_registered_graph_loader() {
    use nara_asset::AssetPlugin;
    use std::convert::Infallible;

    struct CustomLoader(AnimationGraph);
    impl AssetLoader for CustomLoader {
        type Asset = AnimationGraph;
        type Error = Infallible;

        fn cooked_kind(&self) -> Option<NpakEntryKind> {
            Some(NpakEntryKind::AnimationGraph)
        }
        fn load(
            &self,
            _: &[u8],
            _: &mut AssetLoadContext<'_>,
        ) -> Result<AnimationGraph, Infallible> {
            Ok(self.0.clone())
        }
    }

    let mut app = App::new();
    app.add_plugin(AssetPlugin).unwrap();
    let clip = nara_asset::allocate_anonymous_handle::<PropertyAnimationClip>().unwrap();
    app.register_asset_loader(CustomLoader(
        AnimationGraph::new(ClipNode::new(clip).into(), []).unwrap(),
    ))
    .unwrap();
    app.add_plugin(AnimationPlugin).unwrap();
    let mut files = MemoryAssetSource::default();
    files
        .insert(&asset_product_path(CLIP), b"custom graph")
        .unwrap();
    app.set_asset_source(RuntimeAssetSource::from_memory(
        RuntimeAssetMode::Cooked,
        files,
    ))
    .unwrap();
    let world = app.world_mut().unwrap();
    let handle = nara_asset::load_asset_product_sync::<AnimationGraph>(world, CLIP).unwrap();
    assert!(
        world
            .resource::<AssetStates>()
            .state(handle.id())
            .unwrap()
            .dependencies()
            .is_empty()
    );
}
