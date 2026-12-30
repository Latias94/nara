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
    let revision = graph.revision();
    graph.set_dependencies(a, [hard(auxiliary), hard(c), preload]);
    graph.remove_owner(c);
    assert_eq!(graph.revision(), revision);

    graph.set_dependencies(a, [hard(d)]);
    assert_eq!(graph.revision(), revision + 1);
    assert_eq!(graph.dependents_of(b), [d]);
    assert!(graph.dependents_of(auxiliary).is_empty());
    assert!(graph.dependents_of(c).is_empty());
    assert_eq!(graph.dependents_of(d), [a]);
    graph.remove_owner(d);
    assert_eq!(graph.revision(), revision + 2);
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
fn exact_product_leases_pin_singletons_and_deduplicate_overlapping_sets() {
    let [a, b] = [1, 2].map(product);
    let registry = AssetLeaseRegistry::default();
    assert!(registry.acquire_products([]).products().is_empty());
    let single = registry.acquire_products(std::iter::once(a));
    let batch = registry.acquire_products([b, a, a, b]);
    assert_eq!(single.products(), [a]);
    assert_eq!(batch.products(), [a, b]);
    assert_eq!(registry.lease_count(a), 2);
    drop(batch);
    assert_eq!(registry.leased_products(), [a]);
    drop(single);
    assert!(registry.leased_products().is_empty());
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
        AssetAppExt, AssetLease, AssetLoadContext, AssetLoadError, AssetLoader, AssetPlugin,
        AssetServer, AssetStates, Assets, Handle, PreparedAsset, RuntimeAssetBackend,
        RuntimeAssetMode, RuntimeAssetPayload, RuntimeAssetSource, evict_runtime_asset,
        load_asset_product_sync, prepare_asset_product, reload_asset_product_sync,
        source::{MemoryAssetSource, asset_product_path},
    };
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    use nara_ecs::{Resource, World};

    #[test]
    fn cold_refresh_keeps_publication_until_a_candidate_commits() {
        use nara_asset::{
            AssetResidency, AssetResolutionState, AssetResolver, AssetSlot, LoadState,
        };

        let owner = product(1);
        let old_dependency = product(2);
        let new_dependency =
            AssetProductRef::named(old_dependency.source_id(), "variation").unwrap();
        struct Backend {
            owner: AssetProductRef,
            dependency: AssetProductRef,
            stage: Arc<AtomicUsize>,
            probes: Arc<AtomicUsize>,
            reads: Arc<AtomicUsize>,
        }
        impl RuntimeAssetBackend for Backend {
            fn mode(&self) -> RuntimeAssetMode {
                RuntimeAssetMode::Cooked
            }

            fn read_asset(
                &self,
                id: nara_core::AssetId,
                kind: Option<NpakEntryKind>,
            ) -> Result<Vec<u8>, AssetLoadError> {
                self.read_product(AssetProductRef::primary(id), kind)
                    .map(|payload| payload.bytes)
            }

            fn read_product(
                &self,
                reference: AssetProductRef,
                _: Option<NpakEntryKind>,
            ) -> Result<RuntimeAssetPayload, AssetLoadError> {
                let stage = self.stage.load(Ordering::Acquire);
                let bytes = if reference == self.owner {
                    self.reads.fetch_add(1, Ordering::Relaxed);
                    vec![stage as u8]
                } else if reference == self.dependency && stage == 1 {
                    return Err(AssetLoadError::NotResident { reference });
                } else if reference == self.dependency {
                    vec![9]
                } else {
                    return Err(AssetLoadError::NotFound { reference });
                };
                Ok(RuntimeAssetPayload::new(bytes, self.mode()))
            }

            fn residency_generation(&self) -> Option<u64> {
                Some(self.stage.load(Ordering::Acquire) as u64)
            }

            fn probe_resident(
                &self,
                reference: AssetProductRef,
                _: Option<NpakEntryKind>,
            ) -> Result<(), AssetLoadError> {
                self.probes.fetch_add(1, Ordering::Relaxed);
                if reference != self.dependency && reference != self.owner {
                    return Err(AssetLoadError::NotFound { reference });
                }
                if reference == self.dependency && self.stage.load(Ordering::Acquire) == 1 {
                    return Err(AssetLoadError::NotResident { reference });
                }
                Ok(())
            }
        }

        struct RefreshLoader {
            old: AssetProductRef,
            new: AssetProductRef,
        }
        impl AssetLoader for RefreshLoader {
            type Asset = u8;
            type Error = AssetLoadError;

            fn cooked_kind(&self) -> Option<NpakEntryKind> {
                Some(NpakEntryKind::Raw)
            }

            fn load(
                &self,
                bytes: &[u8],
                context: &mut AssetLoadContext<'_>,
            ) -> Result<u8, AssetLoadError> {
                if bytes == [0] {
                    context.record_dependency(AssetDependencyEdge::new(
                        self.old,
                        None,
                        AssetDependencyKind::Hard,
                    ));
                    return Ok(7);
                }
                let dependency = context.read_product_dependency(self.new, None)?;
                if bytes == [2] {
                    return Err(std::io::Error::other("bad refresh candidate").into());
                }
                Ok(dependency[0])
            }
        }

        let stage = Arc::new(AtomicUsize::new(0));
        let reads = Arc::new(AtomicUsize::new(0));
        let probes = Arc::new(AtomicUsize::new(0));
        let mut app = App::new();
        app.add_plugin(AssetPlugin)
            .unwrap()
            .register_asset_loader(RefreshLoader {
                old: old_dependency,
                new: new_dependency,
            })
            .unwrap()
            .set_asset_source(RuntimeAssetSource::new(Backend {
                owner,
                dependency: new_dependency,
                stage: stage.clone(),
                reads: reads.clone(),
                probes: probes.clone(),
            }))
            .unwrap();
        let handle = load_asset_product_sync::<u8>(app.world_mut().unwrap(), owner).unwrap();
        let slot = AssetSlot::Product(owner);
        let first_revision = app.world().resource::<Assets<u8>>().slot_revision(handle);
        let first_version = app
            .world()
            .resource::<AssetStates>()
            .version(handle.id())
            .unwrap();
        let assert_publication = |app: &App, state, value, dependency| {
            let resolution = AssetResolver::resolve(app.world(), Some(&slot));
            assert_eq!(resolution.handle, Some(handle));
            assert_eq!(resolution.state, state);
            assert_eq!(resolution.value, Some(&value));
            assert_eq!(
                app.world()
                    .resource::<AssetStates>()
                    .state(handle.id())
                    .unwrap()
                    .dependencies(),
                [dependency]
            );
            assert_eq!(
                app.world()
                    .resource::<AssetServer>()
                    .dependency_graph()
                    .dependencies_of(owner)[0]
                    .target,
                dependency
            );
        };
        assert_publication(&app, AssetResolutionState::Ready, 7, old_dependency);

        stage.store(1, Ordering::Release);
        assert!(
            matches!(reload_asset_product_sync::<u8>(app.world_mut().unwrap(), owner),
            Err(AssetLoadError::NotResident { reference }) if reference == new_dependency)
        );
        for _ in 0..4 {
            let source = app.world().resource::<RuntimeAssetSource>();
            assert!(
                matches!(source.residency(new_dependency, None), AssetResidency::Cold(reference) if reference == new_dependency)
            );
            assert!(!source.is_resident(new_dependency, None));
            assert_eq!(
                AssetResolver::request(app.world_mut().unwrap(), &slot).unwrap(),
                Some(handle)
            );
            app.step_fixed(std::time::Duration::from_millis(10))
                .unwrap();
            assert_publication(&app, AssetResolutionState::Stale, 7, old_dependency);
        }
        assert_eq!(probes.load(Ordering::Relaxed), 1);
        assert_eq!(reads.load(Ordering::Relaxed), 2);

        let drive = |app: &mut App, ready: fn(&LoadState) -> bool| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            loop {
                app.step_fixed(std::time::Duration::from_millis(10))
                    .unwrap();
                if ready(
                    app.world()
                        .resource::<AssetStates>()
                        .state(handle.id())
                        .unwrap()
                        .load_state(),
                ) {
                    break;
                }
                assert!(std::time::Instant::now() < deadline);
                std::thread::yield_now();
            }
        };
        stage.store(2, Ordering::Release);
        AssetResolver::request(app.world_mut().unwrap(), &slot).unwrap();
        drive(&mut app, |state| matches!(state, LoadState::Failed { .. }));
        assert_publication(&app, AssetResolutionState::Stale, 7, old_dependency);
        assert_eq!(
            app.world().resource::<Assets<u8>>().slot_revision(handle),
            first_revision
        );
        assert_eq!(
            app.world().resource::<AssetStates>().version(handle.id()),
            Some(first_version)
        );
        assert_eq!(probes.load(Ordering::Relaxed), 2);
        assert_eq!(reads.load(Ordering::Relaxed), 3);

        stage.store(3, Ordering::Release);
        AssetResolver::retry(app.world_mut().unwrap(), &slot).unwrap();
        drive(&mut app, |state| matches!(state, LoadState::Loaded));
        assert_publication(&app, AssetResolutionState::Ready, 9, new_dependency);
        assert_ne!(
            app.world().resource::<Assets<u8>>().slot_revision(handle),
            first_revision
        );
        assert!(
            app.world()
                .resource::<AssetStates>()
                .version(handle.id())
                .unwrap()
                > first_version
        );
        assert_eq!(reads.load(Ordering::Relaxed), 4);
    }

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
                dependency_edges: Vec::new(),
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
        let server = app.world().resource::<AssetServer>();
        let [imported_edge, explicit] = server.dependency_graph().dependencies_of(owner) else {
            panic!("expected an importer edge and a typed edge");
        };
        assert_eq!(imported_edge.target, imported);
        assert_eq!(imported_edge.kind, AssetDependencyKind::Hard);
        assert!(imported_edge.is_embedded());
        assert_eq!(*explicit, edge);
        let imported_edge = *imported_edge;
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
    fn budget_rechecks_lease_before_removing_typed_product_and_graph_edges() {
        let [owner, other] = [1, 2].map(product);
        let mut app = App::new();
        app.add_plugin(AssetPlugin).unwrap();
        app.register_asset_loader(Loader(hard(other))).unwrap();
        app.set_asset_source(RuntimeAssetSource::new(PayloadBackend {
            owner,
            imported: other,
            reject: false,
        }))
        .unwrap();
        let world = app.world_mut().unwrap();
        let handle = load_asset_product_sync::<u8>(world, owner).unwrap();
        let mut tracker = nara_asset::AssetResidencyTracker::default();
        let policy = nara_asset::AssetResidencyPolicy {
            count: Some((0, 0)),
            ..Default::default()
        };
        tracker.touch(owner, 0, 1, false);
        let lease = world.resource::<AssetServer>().acquire_lease(owner);
        tracker.evict_assets::<u8>(world, 1, policy).unwrap();
        assert!(world.resource::<Assets<u8>>().contains(handle));
        assert_eq!(tracker.stats().evicted_count, 0);
        drop(lease);
        tracker.evict_assets::<u8>(world, 2, policy).unwrap();
        assert!(!world.resource::<Assets<u8>>().contains(handle));
        assert_eq!(tracker.stats().evicted_bytes, 1);
        assert!(
            world
                .resource::<AssetServer>()
                .dependency_graph()
                .dependencies_of(owner)
                .is_empty()
        );
        assert_eq!(load_asset_product_sync::<u8>(world, owner).unwrap(), handle);
    }

    #[test]
    fn eviction_flushes_lease_acquisition_before_checking_the_registry() {
        #[derive(Resource)]
        struct HeldLease(AssetLease);

        let (tx, rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let [owner, other] = [1, 2].map(product);
            let mut app = App::new();
            app.add_plugin(AssetPlugin).unwrap();
            app.register_asset_loader(Loader(hard(other))).unwrap();
            app.set_asset_source(RuntimeAssetSource::new(PayloadBackend {
                owner,
                imported: other,
                reject: false,
            }))
            .unwrap();
            let world = app.world_mut().unwrap();
            load_asset_product_sync::<u8>(world, owner).unwrap();
            world.commands().queue(move |world: &mut World| {
                let lease = world.resource::<AssetServer>().acquire_lease(other);
                world.insert_resource(HeldLease(lease));
            });
            assert_eq!(evict_runtime_asset::<u8>(world, owner).unwrap(), Some(7));
            assert_eq!(world.resource::<HeldLease>().0.products(), [other]);
            assert!(world.resource::<AssetServer>().leases().is_leased(other));
            tx.send(()).unwrap();
        });
        rx.recv_timeout(std::time::Duration::from_secs(5))
            .expect("eviction blocked while flushing a lease acquisition");
        worker.join().unwrap();
    }

    #[test]
    fn reentrant_publication_keeps_the_newest_slot_and_its_edges() {
        #[derive(Resource)]
        struct ReplaceOnAdd(Option<(Handle<u8>, PreparedAsset<u8>)>);

        let [owner, original, outer, inner] = [1, 2, 3, 4].map(product);
        let source = |imported| {
            RuntimeAssetSource::new(PayloadBackend {
                owner,
                imported,
                reject: false,
            })
        };
        let mut app = App::new();
        app.add_plugin(AssetPlugin).unwrap();
        app.world_mut()
            .unwrap()
            .register_component_hooks::<Assets<u8>>()
            .on_add(|mut world, _| {
                let replace = world
                    .get_resource_mut::<ReplaceOnAdd>()
                    .and_then(|mut pending| pending.0.take());
                if let Some((handle, asset)) = replace {
                    world
                        .commands()
                        .queue(move |world: &mut World| asset.publish(world, handle).unwrap());
                }
            });
        app.register_asset_loader(Loader(hard(original))).unwrap();
        app.set_asset_source(source(original)).unwrap();
        let world = app.world_mut().unwrap();
        let handle = load_asset_product_sync::<u8>(world, owner).unwrap();
        let inner_candidate =
            prepare_asset_product(&source(inner), owner, &Loader(hard(inner))).unwrap();
        world.insert_resource(ReplaceOnAdd(Some((handle, inner_candidate))));
        let outer_candidate =
            prepare_asset_product(&source(outer), owner, &Loader(hard(outer))).unwrap();
        outer_candidate.publish(world, handle).unwrap();

        let states = world.resource::<AssetStates>();
        let state = states.state(handle.id()).unwrap();
        assert_eq!(state.version().raw(), 3);
        assert_eq!(state.dependencies(), [inner]);
        assert_eq!(
            states.published_slot_revision(handle.id()),
            Some(&world.resource::<Assets<u8>>().slot_revision(handle))
        );
        let graph = world.resource::<AssetServer>().dependency_graph();
        assert_eq!(graph.dependents_of(inner), [owner]);
        assert!(graph.dependents_of(outer).is_empty());
        assert!(graph.dependents_of(original).is_empty());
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

    #[test]
    fn asset_store_get_mut_preserves_dependencies_and_insert_clears_product_dependencies() {
        use nara_ecs::bevy_ecs::system::RunSystemOnce;

        let [owner, imported, typed] = [1, 2, 3].map(product);
        let edge = AssetDependencyEdge::new(
            typed,
            Some(NpakEntryKind::Image),
            AssetDependencyKind::Preload,
        );
        let mut app = App::new();
        app.add_plugin(AssetPlugin).unwrap();
        app.register_asset_loader(Loader(edge)).unwrap();
        app.set_asset_source(RuntimeAssetSource::new(PayloadBackend {
            owner,
            imported,
            reject: false,
        }))
        .unwrap();

        let world = app.world_mut().unwrap();
        let handle = load_asset_product_sync::<u8>(world, owner).unwrap();
        let before = world
            .resource::<AssetStates>()
            .state(handle.id())
            .unwrap()
            .dependencies()
            .to_vec();
        assert_eq!(before, vec![imported, typed]);

        // In-place mutation must preserve tracked dependency metadata.
        world
            .run_system_once(move |mut store: nara_asset::AssetStore<'_, u8>| {
                *store.get_mut(handle).unwrap().unwrap() = 42;
            })
            .unwrap();
        assert_eq!(
            world
                .resource::<AssetStates>()
                .state(handle.id())
                .unwrap()
                .dependencies(),
            before.as_slice()
        );
        assert_eq!(
            world
                .resource::<AssetServer>()
                .dependency_graph()
                .dependencies_of(owner)
                .len(),
            2
        );

        // Replacing the asset via AssetStore::insert clears stale dependency edges on AssetServer.
        world
            .run_system_once(move |mut store: nara_asset::AssetStore<'_, u8>| {
                store.insert(handle, 99).unwrap();
            })
            .unwrap();
        assert!(
            world
                .resource::<AssetStates>()
                .state(handle.id())
                .unwrap()
                .dependencies()
                .is_empty()
        );
        assert!(
            world
                .resource::<AssetServer>()
                .dependency_graph()
                .dependencies_of(owner)
                .is_empty()
        );
    }
}

#[cfg(all(feature = "runtime", feature = "cooked-portable"))]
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
        let cancel = SegmentCancellation::default();
        let request = pin!(source.request_product(key, &cancel));
        assert!(matches!(
            request.poll(&mut Context::from_waker(Waker::noop())),
            Poll::Ready(Err(_))
        ));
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

    fn two_segments(
        boot: AssetProductRef,
        later: AssetProductRef,
        bytes: &[u8],
    ) -> (SegmentedAssetBackend, Vec<u8>, Arc<AtomicUsize>) {
        let boot_pack = pack(boot, b"boot", NpakCompression::None);
        let later_pack = pack(later, bytes, NpakCompression::Lz4);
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
        (backend, boot_pack, gets)
    }

    fn fetch(source: &RuntimeAssetSource, key: AssetProductRef) {
        let cancel = SegmentCancellation::default();
        let request = pin!(source.request_product(key, &cancel));
        assert!(matches!(
            request.poll(&mut Context::from_waker(Waker::noop())),
            Poll::Ready(Ok(()))
        ));
    }

    #[test]
    fn lease_registration_expires_with_the_mount_even_when_the_backend_is_retained() {
        let [boot, later] = [1, 2].map(product);
        let segment = SegmentId(1);
        let (old, _, _) = two_segments(boot, later, b"previous mount");
        let (new, _, _) = two_segments(boot, later, b"current mount");
        let old_source = RuntimeAssetSource::new(old.clone());
        let new_source = RuntimeAssetSource::new(new.clone());
        fetch(&old_source, later);
        fetch(&new_source, later);
        let mut app = App::new();
        app.add_plugin(AssetPlugin).unwrap();
        app.set_asset_source(old_source.clone().with_product_overrides([], None))
            .unwrap();
        let old_pin = app.world().resource::<AssetServer>().acquire_lease(later);
        assert!(!old.evict_segment(segment));
        drop(old_pin);

        app.set_asset_source(new_source).unwrap();
        let pin = app.world().resource::<AssetServer>().acquire_lease(later);
        assert!(old.evict_segment(segment));
        assert!(!old_source.is_resident(later, None));
        assert!(!new.evict_segment(segment));
        drop(pin);
        assert!(new.evict_segment(segment));
    }

    #[test]
    fn cold_probes_never_fetch_or_stage_and_pins_block_pack_eviction() {
        let [boot, later, absent] = [1, 2, 3].map(product);
        let segment = SegmentId(1);
        let (backend, boot_pack, gets) = two_segments(boot, later, &vec![3; 256 * 1024]);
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
        fetch(&source, later);
        assert_eq!(gets.load(Ordering::Relaxed), 1);
        let output = backend.budget_used(SegmentMemory::ResidentOutput);
        assert!(output >= 256 * 1024);
        assert!(source.is_resident(later, Some(NpakEntryKind::Raw)));
        assert!(!source.is_resident(later, Some(NpakEntryKind::Image)));
        assert_eq!(backend.budget_used(SegmentMemory::ResidentOutput), output);
        assert!(!backend.evict_segment(segment));
        let policy = nara_asset::AssetResidencyPolicy {
            bytes: Some((0, 0)),
            ..Default::default()
        };
        backend.maintain_residency(policy);
        let stats = backend.maintain_residency(policy);
        assert_eq!((stats.pinned_count, stats.resident_bytes), (1, output));
        drop(lease);
        assert!(backend.evict_segment(segment));
        assert_eq!(backend.budget_used(SegmentMemory::ResidentOutput), 0);
        assert!(!source.is_resident(later, None));
        assert_eq!(gets.load(Ordering::Relaxed), 1);
    }
}

#[cfg(feature = "runtime")]
#[test]
fn eviction_returns_reentrant_values_and_pin_snapshots_without_lock_guards() {
    use std::sync::Arc;
    let pins = Arc::new(AssetLeaseRegistry::new());
    let root = product(1);
    let other = product(2);
    let mut store = nara_asset::Assets::default();
    let handle = nara_asset::allocate_anonymous_handle().unwrap();
    store.insert(handle, pins.acquire(other));
    let lease = pins.acquire(root);
    let snapshot = AssetLeaseRegistry::pinned_products(vec![pins.clone(), pins.clone()]);
    assert!(pins.take_unleased(root, &mut store, handle).is_none());
    drop(lease);
    let removed = pins.take_unleased(root, &mut store, handle).unwrap();
    assert_eq!(pins.lease_count(other), 1);
    let again = pins.acquire(root);
    drop(removed);
    assert!(!pins.is_leased(other));
    drop(again);
    assert_eq!(snapshot.into_iter().collect::<Vec<_>>(), [root, other]);
    assert!(pins.leased_products().is_empty());
}
