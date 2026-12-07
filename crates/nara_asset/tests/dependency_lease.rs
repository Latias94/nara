use nara_asset::{
    AssetDependencyEdge, AssetDependencyGraph, AssetDependencyKind, AssetLeaseRegistry,
    AssetProductRef, NpakEntryKind,
};
use nara_core::AssetId;

fn product(id: u128) -> AssetProductRef {
    AssetProductRef::primary(AssetId::try_from_uuid(uuid::Uuid::from_u128(id)).unwrap())
}

fn hard(target: AssetProductRef) -> AssetDependencyEdge {
    AssetDependencyEdge::new(target, Some(NpakEntryKind::Raw), AssetDependencyKind::Hard)
}

#[test]
fn graph_indexes_exact_products_and_replaces_outgoing_edges() {
    let [a, b, c, d] = [1, 2, 3, 4].map(product);
    let auxiliary = AssetProductRef::named(b.source_id(), "child").unwrap();
    let preload =
        AssetDependencyEdge::new(b, Some(NpakEntryKind::Image), AssetDependencyKind::Preload);
    let mut graph = AssetDependencyGraph::default();
    graph.set_dependencies(a, [hard(c), preload, hard(auxiliary), hard(c)]);
    graph.set_dependencies(d, [preload]);
    assert_eq!(
        graph.dependencies_of(a),
        [preload, hard(auxiliary), hard(c)]
    );
    assert_eq!(graph.dependents_of(b), [a, d]);
    assert_eq!(graph.dependents_of(auxiliary), [a]);
    assert_eq!(graph.dependents_of(c), [a]);

    graph.set_dependencies(a, [hard(d)]);
    assert_eq!(graph.dependents_of(b), [d]);
    assert!(graph.dependents_of(auxiliary).is_empty());
    assert!(graph.dependents_of(c).is_empty());
    assert_eq!(graph.dependents_of(d), [a]);
    graph.remove_owner(d);
    assert!(graph.dependencies_of(d).is_empty());
    assert!(graph.dependents_of(b).is_empty());
    assert_eq!(graph.dependents_of(d), [a]);
}

#[test]
fn transitive_queries_are_sorted_and_exclude_the_origin_in_cycles() {
    let [a, b, c, d] = [1, 2, 3, 4].map(product);
    let mut graph = AssetDependencyGraph::default();
    graph.set_dependencies(a, [hard(a)]);
    assert!(graph.transitive_dependencies(a).is_empty());
    assert!(graph.transitive_dependents(a).is_empty());

    graph.set_dependencies(a, [hard(b)]);
    graph.set_dependencies(b, [hard(a)]);
    assert_eq!(graph.transitive_dependencies(a), [b]);
    assert_eq!(graph.transitive_dependents(a), [b]);

    graph.set_dependencies(b, [hard(c)]);
    graph.set_dependencies(c, [hard(a)]);
    assert_eq!(graph.transitive_dependencies(a), [b, c]);
    assert_eq!(graph.transitive_dependents(a), [b, c]);

    graph.set_dependencies(a, [hard(d), hard(c)]);
    graph.set_dependencies(d, [hard(b)]);
    graph.set_dependencies(c, [hard(b)]);
    graph.remove_owner(b);
    assert_eq!(graph.transitive_dependencies(a), [b, c, d]);
    assert_eq!(graph.transitive_dependents(b), [a, c, d]);
}

#[test]
fn closure_clones_pin_exact_products_until_the_last_drop() {
    let [root, required, preload, weak, weak_child, replacement] = [1, 2, 3, 4, 5, 6].map(product);
    let mut graph = AssetDependencyGraph::default();
    graph.set_dependencies(
        root,
        [
            hard(required),
            AssetDependencyEdge::new(weak, None, AssetDependencyKind::Weak),
        ],
    );
    graph.set_dependencies(
        required,
        [
            hard(root),
            AssetDependencyEdge::new(preload, None, AssetDependencyKind::Preload),
        ],
    );
    graph.set_dependencies(weak, [hard(weak_child)]);
    let registry = AssetLeaseRegistry::default();
    let first = registry.acquire_closure(root, &graph);
    let clone = first.clone();
    assert_eq!(first.products(), [root, required, preload]);
    assert_eq!(registry.leased_products(), [root, required, preload]);
    for reference in first.products() {
        assert_eq!(registry.lease_count(*reference), 2);
    }
    assert_eq!(
        registry.evictable_candidates([weak_child, preload, weak, root, weak]),
        [weak, weak_child]
    );

    graph.set_dependencies(root, [hard(replacement)]);
    let next = registry.acquire_closure(root, &graph);
    let direct = registry.acquire(required);
    std::thread::spawn(move || drop(first)).join().unwrap();
    assert_eq!(registry.lease_count(required), 2);
    drop(clone);
    assert!(!registry.is_leased(preload));
    assert_eq!(registry.leased_products(), [root, required, replacement]);
    drop(direct);
    drop(next);
    assert!(registry.leased_products().is_empty());
}

#[cfg(feature = "runtime")]
mod runtime {
    use super::*;
    use nara_app::App;
    use nara_asset::{
        AssetAppExt, AssetLoadContext, AssetLoadError, AssetLoader, AssetPlugin, AssetServer,
        AssetStates, RuntimeAssetBackend, RuntimeAssetMode, RuntimeAssetPayload,
        RuntimeAssetSource, evict_runtime_asset, load_asset_product_sync, prepare_asset_product,
        reload_asset_product_sync,
        source::{MemoryAssetSource, asset_product_path},
    };

    struct PayloadBackend {
        owner: AssetProductRef,
        imported: AssetProductRef,
        reject: bool,
    }

    impl RuntimeAssetBackend for PayloadBackend {
        fn mode(&self) -> RuntimeAssetMode {
            RuntimeAssetMode::Cooked
        }

        fn read_asset(
            &self,
            id: AssetId,
            expected: Option<NpakEntryKind>,
        ) -> Result<Vec<u8>, AssetLoadError> {
            self.read_product(AssetProductRef::primary(id), expected)
                .map(|payload| payload.bytes)
        }

        fn read_product(
            &self,
            reference: AssetProductRef,
            _: Option<NpakEntryKind>,
        ) -> Result<RuntimeAssetPayload, AssetLoadError> {
            if reference != self.owner {
                return Err(AssetLoadError::NotFound { reference });
            }
            Ok(RuntimeAssetPayload {
                bytes: vec![u8::from(self.reject)],
                mode: self.mode(),
                dependencies: vec![self.imported],
            })
        }
    }

    struct Loader(AssetDependencyEdge);

    impl AssetLoader for Loader {
        type Asset = u8;
        type Error = std::io::Error;

        fn cooked_kind(&self) -> Option<NpakEntryKind> {
            Some(NpakEntryKind::Raw)
        }

        fn load(
            &self,
            bytes: &[u8],
            context: &mut AssetLoadContext<'_>,
        ) -> Result<u8, Self::Error> {
            context.record_dependency(self.0);
            if bytes == [0] {
                Ok(7)
            } else {
                Err(std::io::Error::other("bad candidate"))
            }
        }
    }

    #[test]
    fn loader_publication_and_eviction_update_graph_and_keep_failed_candidates_private() {
        let [owner, imported, typed, rejected] = [1, 2, 3, 4].map(product);
        let edge = AssetDependencyEdge::new(
            typed,
            Some(NpakEntryKind::Image),
            AssetDependencyKind::Preload,
        );
        let source = |imported, reject| {
            RuntimeAssetSource::new(PayloadBackend {
                owner,
                imported,
                reject,
            })
        };
        let mut app = App::new();
        app.add_plugin(AssetPlugin).unwrap();
        app.register_asset_loader(Loader(edge)).unwrap();
        let valid = source(imported, false);
        app.set_asset_source(valid.clone()).unwrap();
        let observed = prepare_asset_product(&valid, owner, &Loader(edge)).unwrap();
        assert_eq!(observed.dependencies(), [imported, typed]);
        assert!(
            app.world()
                .resource::<AssetServer>()
                .dependency_graph()
                .dependencies_of(owner)
                .is_empty()
        );

        let handle = load_asset_product_sync::<u8>(app.world_mut().unwrap(), owner).unwrap();
        let imported_edge = AssetDependencyEdge::new(imported, None, AssetDependencyKind::Hard);
        let server = app.world().resource::<AssetServer>();
        assert_eq!(
            server.dependency_graph().dependencies_of(owner),
            [imported_edge, edge]
        );
        assert_eq!(
            app.world()
                .resource::<AssetStates>()
                .state(handle.id())
                .unwrap()
                .dependencies(),
            [imported, typed]
        );
        let lease = server.acquire_lease_closure(owner);

        app.set_asset_source(source(rejected, true)).unwrap();
        let world = app.world_mut().unwrap();
        assert!(reload_asset_product_sync::<u8>(world, owner).is_err());
        let graph = world.resource::<AssetServer>().dependency_graph();
        assert_eq!(graph.dependencies_of(owner), [imported_edge, edge]);
        assert!(graph.dependents_of(rejected).is_empty());
        assert_eq!(evict_runtime_asset::<u8>(world, owner).unwrap(), None);
        drop(lease);
        assert_eq!(evict_runtime_asset::<u8>(world, owner).unwrap(), Some(7));
        assert!(
            world
                .resource::<AssetServer>()
                .dependency_graph()
                .dependents_of(imported)
                .is_empty()
        );
    }

    #[test]
    fn memory_and_overlays_probe_exact_keys_and_preserve_precedence() {
        let [primary, missing, override_key] = [1, 2, 3].map(product);
        let auxiliary = AssetProductRef::named(primary.source_id(), "mip").unwrap();
        let mut files = MemoryAssetSource::new();
        for key in [primary, auxiliary] {
            files
                .insert(&asset_product_path(key), vec![0; 1024 * 1024])
                .unwrap();
        }
        let source = RuntimeAssetSource::from_memory_products(
            RuntimeAssetMode::Cooked,
            files,
            [
                (primary, NpakEntryKind::Raw),
                (auxiliary, NpakEntryKind::Image),
            ],
        );
        assert!(source.is_resident(primary, Some(NpakEntryKind::Raw)));
        assert!(source.is_resident(auxiliary, Some(NpakEntryKind::Image)));
        assert!(!source.is_resident(auxiliary, Some(NpakEntryKind::Raw)));
        assert!(!source.is_resident(missing, None));

        let overlay =
            RuntimeAssetSource::from_memory(RuntimeAssetMode::Cooked, MemoryAssetSource::new())
                .with_product_overrides(
                    [(override_key, NpakEntryKind::Font, vec![0; 1024 * 1024])],
                    Some(source),
                );
        assert!(overlay.is_resident(primary, Some(NpakEntryKind::Raw)));
        assert!(overlay.is_resident(override_key, Some(NpakEntryKind::Font)));
        assert!(!overlay.is_resident(override_key, Some(NpakEntryKind::Image)));
        assert!(!overlay.is_resident(missing, None));
    }
}

#[cfg(all(feature = "runtime", feature = "cooked"))]
mod cooked {
    use std::{
        future::Future,
        pin::pin,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        task::{Context, Poll, Waker},
    };

    use super::*;
    use nara_app::App;
    use nara_asset::{
        AssetAppExt, AssetPlugin, AssetServer, RuntimeAssetSource, SegmentBudgetConfig,
        SegmentCancellation, SegmentError, SegmentGet, SegmentHttpResponse, SegmentMemory,
        SegmentSink, SegmentTransport, SegmentedAssetBackend,
        cooked::{
            AssetBuildManifest, AssetSegmentDescriptor, AssetSegmentProduct, NpakArchive,
            NpakCompression, NpakInput, SegmentId, encode_npak,
        },
    };

    fn pack(key: AssetProductRef, payload: &[u8], codec: NpakCompression) -> Vec<u8> {
        encode_npak(&[NpakInput::for_product(
            key,
            NpakEntryKind::Raw,
            payload,
            codec,
        )])
        .unwrap()
    }

    #[test]
    fn archive_probe_reads_the_toc_without_decoding_a_compressed_payload() {
        let key = product(1);
        let bytes = vec![0x61; 256 * 1024];
        let mut archive = pack(key, &bytes, NpakCompression::Lz4);
        let entry = *NpakArchive::from_bytes(archive.clone())
            .unwrap()
            .entry_product(key)
            .unwrap();
        assert_eq!(entry.compression, NpakCompression::Lz4);
        // Break only the compressed block. The validated TOC still proves it is mounted.
        let start = entry.offset as usize;
        archive[start..start + entry.stored_len as usize].fill(0);
        let source = RuntimeAssetSource::from_npak_bytes(archive).unwrap();
        assert!(source.is_resident(key, Some(NpakEntryKind::Raw)));
        assert!(!source.is_resident(key, Some(NpakEntryKind::Audio)));
        assert!(!source.is_resident(product(2), None));
        assert!(source.backend().read_resident(key, None).is_err());
    }

    struct InMemoryTransport {
        gets: Arc<AtomicUsize>,
        bytes: Vec<u8>,
    }

    impl SegmentTransport for InMemoryTransport {
        fn get(
            &self,
            request: SegmentGet,
            sink: SegmentSink,
        ) -> Result<Box<dyn Send + Sync>, SegmentError> {
            self.gets.fetch_add(1, Ordering::Relaxed);
            sink.response(SegmentHttpResponse::Full)?;
            for chunk in self.bytes.chunks(request.max_chunk_bytes) {
                sink.push(chunk)?;
            }
            sink.complete(Ok(()));
            Ok(Box::new(()))
        }
    }

    fn descriptor(bytes: &[u8]) -> AssetSegmentDescriptor {
        AssetSegmentDescriptor {
            digest: blake3::hash(bytes),
            byte_len: bytes.len() as u64,
            product_count: 1,
            dependencies: Vec::new(),
        }
    }

    #[test]
    fn cold_probes_never_fetch_or_stage_and_pins_block_pack_eviction() {
        let [boot, later, absent] = [1, 2, 3].map(product);
        let boot_pack = pack(boot, b"boot", NpakCompression::None);
        let later_pack = pack(later, &vec![3; 256 * 1024], NpakCompression::Lz4);
        let segment = SegmentId(1);
        let manifest = AssetBuildManifest::new(
            descriptor(&boot_pack),
            vec![descriptor(&later_pack)],
            [
                (
                    boot,
                    AssetSegmentProduct {
                        segment: SegmentId::BOOT,
                        kind: NpakEntryKind::Raw,
                    },
                ),
                (
                    later,
                    AssetSegmentProduct {
                        segment,
                        kind: NpakEntryKind::Raw,
                    },
                ),
            ]
            .into(),
        )
        .unwrap();
        let gets = Arc::new(AtomicUsize::new(0));
        let backend = SegmentedAssetBackend::new(
            manifest,
            InMemoryTransport {
                gets: gets.clone(),
                bytes: later_pack,
            },
            SegmentBudgetConfig::default(),
        );
        let fallback = RuntimeAssetSource::from_npak_bytes(boot_pack)
            .unwrap()
            .with_product_overrides(
                [
                    (later, NpakEntryKind::Raw, vec![42]),
                    (absent, NpakEntryKind::Raw, vec![17]),
                ],
                None,
            );
        let source =
            RuntimeAssetSource::new(backend.clone()).with_product_overrides([], Some(fallback));
        assert!(
            !source.is_resident(later, Some(NpakEntryKind::Raw)),
            "a cold primary hides the fallback"
        );
        assert!(source.is_resident(absent, Some(NpakEntryKind::Raw)));
        assert_eq!(gets.load(Ordering::Relaxed), 0);
        for budget in [
            SegmentMemory::Transfer,
            SegmentMemory::InputDecode,
            SegmentMemory::ResidentOutput,
        ] {
            assert_eq!(backend.budget_used(budget), 0);
        }

        let mut app = App::new();
        app.add_plugin(AssetPlugin).unwrap();
        app.set_asset_source(source.clone()).unwrap();
        let lease = app.world().resource::<AssetServer>().acquire_lease(later);
        let cancel = SegmentCancellation::default();
        let request = pin!(source.request_product(later, &cancel));
        assert!(matches!(
            request.poll(&mut Context::from_waker(Waker::noop())),
            Poll::Ready(Ok(()))
        ));
        assert_eq!(gets.load(Ordering::Relaxed), 1);
        let output = backend.budget_used(SegmentMemory::ResidentOutput);
        assert!(output >= 256 * 1024);
        assert!(source.is_resident(later, Some(NpakEntryKind::Raw)));
        assert!(!source.is_resident(later, Some(NpakEntryKind::Image)));
        assert_eq!(backend.budget_used(SegmentMemory::ResidentOutput), output);
        assert!(!backend.evict_segment(segment));
        drop(lease);
        assert!(backend.evict_segment(segment));
        assert_eq!(backend.budget_used(SegmentMemory::ResidentOutput), 0);
        assert!(!source.is_resident(later, None));
        assert_eq!(gets.load(Ordering::Relaxed), 1);
    }
}
