#[test]
fn loading_releases_the_slot_mutex_and_dropping_the_leader_allows_a_retry() {
    let slot = super::ImportSlot::default();
    let (leader, cached) = slot.begin();
    assert!(cached.is_none());
    assert!(matches!(
        *slot.state.try_lock().unwrap(),
        super::ImportState::Loading
    ));
    drop(leader);
    assert!(matches!(
        *slot.state.try_lock().unwrap(),
        super::ImportState::Failed
    ));
    let (_retry, cached) = slot.begin();
    assert!(cached.is_none());
}

#[cfg(feature = "cook")]
#[test]
fn project_import_cache_retries_after_transient_init_failure() {
    use std::fs;
    use std::sync::Mutex;

    let temp = tempfile::tempdir().unwrap();
    let blocker = temp.path().join("project_root");
    // A regular file at the project root causes ImportCache::new to fail initially.
    fs::write(&blocker, b"not-a-dir").unwrap();

    let cache = super::ProjectImportCache {
        max_cache_bytes: 1024 * 1024,
        cache: Mutex::new(None),
        gc: crate::cook::IdleCacheGc::default(),
    };
    assert!(cache.open(&blocker).is_none());

    // Once the transient blocker clears and the directory exists, subsequent opens succeed.
    fs::remove_file(&blocker).unwrap();
    fs::create_dir(&blocker).unwrap();
    assert!(cache.open(&blocker).is_some());
}

#[cfg(feature = "cook")]
mod preview {
    use super::super::*;
    use crate::{AssetMeta, ImportedProduct, NpakEntryKind, cook::SharedDdcConfig};
    use nara_core::ProjectWorkspaceLayout;
    use std::{
        fs, io,
        sync::atomic::{AtomicUsize, Ordering},
    };

    const LIMIT: usize = 16 * 1024 * 1024;

    fn meta() -> AssetMeta {
        AssetMeta::from_ron(
            r#"AssetMeta(
                id:"0193a100-1111-7000-8000-000000000001",
                importer:"test.preview",
                settings:()
            )"#,
        )
        .unwrap()
    }

    fn imports(
        produce: impl Fn(AssetId) -> ImportedBundle + Send + Sync + 'static,
    ) -> (ProjectImports, Arc<AtomicUsize>) {
        crate::cook::advance_lock_clock(Duration::ZERO);
        let calls = Arc::new(AtomicUsize::new(0));
        let count = calls.clone();
        let mut registry = ImporterRegistry::new();
        registry
            .register_path_independent_adapter("test.preview", "v1", move |_, ctx| {
                count.fetch_add(1, Ordering::SeqCst);
                Ok(produce(ctx.source_id()))
            })
            .unwrap();
        (
            ProjectImports::new(registry, "host".into()).with_disk_cache(u64::MAX),
            calls,
        )
    }

    fn preview(
        imports: &ProjectImports,
        root: Option<&Path>,
    ) -> Result<ImportedBundle, ProjectImportError> {
        let meta = meta();
        let ctx = ImportContext::new(&meta, "host");
        let identity = crate::importer::ImportIdentity::resolve(
            imports.registry.resolve(&meta).unwrap(),
            &ctx,
        )
        .unwrap();
        imports
            .import(
                AssetProductRef::primary(ctx.source_id()),
                b"source",
                &ctx,
                root.map(|path| (path, &identity)),
            )
            .map(|(bundle, _)| bundle)
    }

    fn hold_lock(root: &Path) -> fs::File {
        let dir = ProjectWorkspaceLayout::new(root).import_cache_dir();
        fs::create_dir_all(&dir).unwrap();
        let lock = fs::File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(dir.join(ProjectWorkspaceLayout::IMPORT_CACHE_GC_LOCK_FILE))
            .unwrap();
        lock.try_lock().unwrap();
        lock
    }

    fn small(id: AssetId) -> ImportedBundle {
        ImportedBundle::primary_only(id, NpakEntryKind::Raw, vec![42], vec![])
    }

    #[test]
    fn slow_import_outlives_lock_budget_and_is_published_once() {
        let dir = tempfile::tempdir().unwrap();
        let (imports, calls) = imports(|id| {
            // Advance past the preview lock budget, including the post-import check.
            crate::cook::advance_lock_clock(Duration::from_millis(550));
            small(id)
        });
        for _ in 0..2 {
            assert_eq!(
                preview(&imports, Some(dir.path())).unwrap().primary().bytes,
                [42]
            );
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn preview_lock_timeout_imports_once_without_retrying_publication() {
        let dir = tempfile::tempdir().unwrap();
        let _lock = hold_lock(dir.path());
        let (imports, calls) = imports(small);
        assert_eq!(
            preview(&imports, Some(dir.path())).unwrap().primary().bytes,
            [42]
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let cache = imports.disk.as_ref().unwrap().open(dir.path()).unwrap();
        assert_eq!(cache.publish_failures(), 0);
        assert_eq!(cache.stats().misses, 1);
    }

    #[test]
    fn publication_lock_failure_returns_the_original_bundle_once() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_owned();
        let lock = Mutex::new(None);
        let (imports, calls) = imports(move |id| {
            *lock.lock().unwrap() = Some(hold_lock(&root));
            small(id)
        });
        assert_eq!(
            preview(&imports, Some(dir.path())).unwrap().primary().bytes,
            [42]
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let cache = imports.disk.as_ref().unwrap().open(dir.path()).unwrap();
        assert_eq!(cache.publish_failures(), 1);
    }

    #[test]
    fn cancellation_after_production_is_terminal_and_never_publishes() {
        let dir = tempfile::tempdir().unwrap();
        let (imports, calls) = imports(small);
        let cache = ImportCache::new(dir.path()).unwrap().best_effort();
        let mut stop = || calls.load(Ordering::SeqCst) != 0;
        let mut options = ImportCacheOptions::new(&mut stop);
        let result = cache.get_or_import_bundle_bounded(
            &imports.registry,
            b"source",
            &ImportContext::new(&meta(), "host"),
            &mut options,
        );
        assert!(
            matches!(result, Err(ImportCacheError::Io(error)) if error.kind() == io::ErrorKind::Interrupted)
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(cache.prune_configured().unwrap().scanned_entries, 0);
    }

    fn sized(id: AssetId, kind: NpakEntryKind, named: bool, len: usize) -> ImportedBundle {
        if named {
            ImportedBundle::new(
                small(id).primary().clone(),
                vec![ImportedProduct::new(
                    AssetProductRef::named(id, "extra").unwrap(),
                    kind,
                    vec![0; len],
                    vec![],
                )],
            )
            .unwrap()
        } else {
            ImportedBundle::primary_only(id, kind, vec![0; len], vec![])
        }
    }

    fn rejected(result: Result<ImportedBundle, ProjectImportError>, kind: NpakEntryKind) {
        let source = match result {
            Err(ProjectImportError::ReadProduct { source, .. }) => source,
            Err(ProjectImportError::ImportProduct {
                source: crate::ImportError::Adapter(error),
                ..
            }) => *error.downcast::<io::Error>().unwrap(),
            _ => panic!("missing {kind:?} rejection"),
        };
        assert_eq!(source.kind(), io::ErrorKind::FileTooLarge);
        assert_eq!(
            source.to_string(),
            format!("{kind:?} product exceeds {LIMIT} bytes")
        );
    }

    #[test]
    fn preview_rejects_oversize_on_cold_direct_and_contended_paths_once_each() {
        for kind in [NpakEntryKind::Gameplay, NpakEntryKind::AiBundle] {
            for named in [false, true] {
                let dir = tempfile::tempdir().unwrap();
                let (imports, calls) = imports(move |id| sized(id, kind, named, LIMIT + 1));
                rejected(preview(&imports, None), kind);
                rejected(preview(&imports, Some(dir.path())), kind);
                let _lock = hold_lock(dir.path());
                rejected(preview(&imports, Some(dir.path())), kind);
                assert_eq!(calls.load(Ordering::SeqCst), 3);
            }
        }
    }

    #[test]
    fn contended_shared_cache_still_warms_local_cache_after_slow_import() {
        let l2 = tempfile::tempdir().unwrap();
        let _lock = hold_lock(l2.path());
        let shared = ProjectWorkspaceLayout::new(l2.path()).import_cache_dir();
        let local = tempfile::tempdir().unwrap();
        let cache = ImportCache::new(local.path())
            .unwrap()
            .best_effort()
            .with_shared_ddc(SharedDdcConfig::read_write(shared));
        let (imports, calls) = imports(|id| {
            crate::cook::advance_lock_clock(Duration::from_millis(50));
            small(id)
        });
        let mut stop = || false;
        let mut options = ImportCacheOptions::new(&mut stop);
        options.lock_timeout = Some(Duration::from_millis(5));
        for expected in [false, true] {
            let (_, _, hit) = cache
                .get_or_import_bundle_bounded(
                    &imports.registry,
                    b"source",
                    &ImportContext::new(&meta(), "host"),
                    &mut options,
                )
                .unwrap();
            assert_eq!(hit, expected);
            assert_eq!(options.lock_timeout, Some(Duration::from_millis(5)));
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(cache.stats().l1_hits, 1);
        assert_eq!(cache.publish_failures(), 0);
    }

    #[test]
    fn contended_shared_cache_preserves_caller_admission_and_never_reimports() {
        let l2 = tempfile::tempdir().unwrap();
        let _lock = hold_lock(l2.path());
        let shared = ProjectWorkspaceLayout::new(l2.path()).import_cache_dir();
        let local = tempfile::tempdir().unwrap();
        let cache = ImportCache::new(local.path())
            .unwrap()
            .best_effort()
            .with_shared_ddc(SharedDdcConfig::read_write(shared));
        let (imports, calls) = imports(|id| sized(id, NpakEntryKind::Gameplay, true, 2));
        let mut stop = || false;
        let mut options = ImportCacheOptions::new(&mut stop);
        options.product_byte_limit = |_| Some(1);
        options.lock_timeout = Some(Duration::ZERO);
        let result = cache.get_or_import_bundle_bounded(
            &imports.registry,
            b"source",
            &ImportContext::new(&meta(), "host"),
            &mut options,
        );
        assert!(
            matches!(result, Err(ImportCacheError::Io(error)) if error.kind() == io::ErrorKind::FileTooLarge)
        );
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(cache.publish_failures(), 0);
    }

    #[test]
    fn exact_limit_is_admitted_and_legacy_oversize_is_terminal_in_preview_l1_and_l2() {
        for kind in [NpakEntryKind::Gameplay, NpakEntryKind::AiBundle] {
            for named in [false, true] {
                let dir = tempfile::tempdir().unwrap();
                let root = dir.path();
                let (imports, calls) = imports(move |id| sized(id, kind, named, LIMIT));
                let _ = preview(&imports, None).unwrap();
                {
                    let _lock = hold_lock(root);
                    let cache = imports.disk.as_ref().unwrap().open(root).unwrap();
                    let mut stop = || false;
                    let mut options = ImportCacheOptions::new(&mut stop);
                    options.lock_timeout = Some(Duration::ZERO);
                    let (_, _, hit) = cache
                        .get_or_import_bundle_bounded(
                            &imports.registry,
                            b"source",
                            &ImportContext::new(&meta(), "host"),
                            &mut options,
                        )
                        .unwrap();
                    assert!(!hit);
                    assert_eq!(cache.publish_failures(), 0);
                }
                let _ = preview(&imports, Some(root)).unwrap();
                let _ = preview(&imports, Some(root)).unwrap();
                let l1 = ProjectWorkspaceLayout::new(root).import_cache_dir();
                let other = tempfile::tempdir().unwrap();
                let l2_reader = ImportCache::new(other.path())
                    .unwrap()
                    .best_effort()
                    .with_shared_ddc(SharedDdcConfig::read_only(l1.clone()));
                let meta = meta();
                let ctx = ImportContext::new(&meta, "host");
                let read = |cache: &ImportCache| {
                    cache.get_or_import_bundle(&imports.registry, b"source", &ctx)
                };
                assert!(read(&l2_reader).unwrap().1);
                assert_eq!(l2_reader.stats().l2_hits, 1);
                // Both layouts end with the capped product, with no dependencies.
                let path = fs::read_dir(&l1)
                    .unwrap()
                    .map(|e| e.unwrap().path())
                    .find(|p| p.extension().is_some_and(|ext| ext == "bin"))
                    .unwrap();
                let key = blake3::Hash::from_hex(
                    path.file_stem()
                        .unwrap()
                        .to_str()
                        .unwrap()
                        .strip_prefix("bundle-")
                        .unwrap(),
                )
                .unwrap();
                let mut entry = fs::read(&path).unwrap();
                let end = entry.len() - LIMIT;
                entry[end - 4..end].copy_from_slice(&((LIMIT + 1) as u32).to_le_bytes());
                entry.push(0);
                let checksum = blake3::Hasher::new()
                    .update(b"nara.import-cache.bundle.v1\0")
                    .update(key.as_bytes())
                    .update(&entry[36..])
                    .finalize();
                entry[4..36].copy_from_slice(checksum.as_bytes());
                fs::write(path, entry).unwrap();
                rejected(preview(&imports, Some(root)), kind);
                let empty = tempfile::tempdir().unwrap();
                let shared = ImportCache::new(empty.path())
                    .unwrap()
                    .best_effort()
                    .with_shared_ddc(SharedDdcConfig::read_only(l1));
                for cache in [ImportCache::new(root).unwrap(), shared] {
                    assert!(
                        matches!(read(&cache), Err(ImportCacheError::Io(error)) if error.kind() == io::ErrorKind::FileTooLarge)
                    );
                }
                assert_eq!(calls.load(Ordering::SeqCst), 3);
            }
        }
    }
}
