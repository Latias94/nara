use std::{fs, sync::Arc};

use crate::{
    AssetProductRef, ImportError, ImportedBundle, ImportedProduct, ImporterRegistry, NpakEntryKind,
    RuntimeAssetSource,
};

const ENTRY: &str = "0193a100-1111-7000-8000-000000000001";
const IMPORTER: &str = "test.runtime";

fn project(bytes: &[u8]) -> tempfile::TempDir {
    let directory = tempfile::tempdir().unwrap();
    let assets = directory.path().join("assets");
    fs::create_dir(&assets).unwrap();
    fs::write(assets.join("entry.fixture"), bytes).unwrap();
    fs::write(
        assets.join("entry.fixture.meta"),
        format!(r#"(id: "{ENTRY}", importer: "{IMPORTER}", settings: ())"#),
    )
    .unwrap();
    directory
}

#[cfg(feature = "hot-reload")]
impl RuntimeAssetSource {
    pub(crate) fn project_import(
        &self,
        reference: AssetProductRef,
    ) -> Result<Option<Arc<super::ProjectImport>>, crate::AssetLoadError> {
        match &self.import_project {
            Some(project) => project.imported(reference, &project.database()),
            None => Ok(None),
        }
    }
}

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

#[test]
fn concurrent_imports_share_success_and_recover_after_errors_and_panics() {
    use std::{
        sync::{
            Barrier,
            atomic::{AtomicUsize, Ordering},
            mpsc,
        },
        thread,
        time::Duration,
    };

    for failure in [None, Some(false), Some(true)] {
        let calls = Arc::new(AtomicUsize::new(0));
        let observed = calls.clone();
        let release = Arc::new(Barrier::new(2));
        let gate = release.clone();
        let (started, leader) = mpsc::channel();
        let mut registry = ImporterRegistry::new();
        registry
            .register_adapter(IMPORTER, "1", move |bytes, ctx| {
                if observed.fetch_add(1, Ordering::Relaxed) == 0 {
                    started.send(()).unwrap();
                    gate.wait();
                    match failure {
                        Some(true) => panic!("leader panic"),
                        Some(false) => return Err(ImportError::EmptyProductName),
                        None => {}
                    }
                }
                ImportedBundle::new(
                    ImportedProduct::new(
                        AssetProductRef::primary(ctx.source_id()),
                        NpakEntryKind::Raw,
                        bytes.to_vec(),
                        vec![],
                    ),
                    vec![],
                )
            })
            .unwrap();
        let root = project(b"shared");
        let source = RuntimeAssetSource::from_project_dir_with_importers(
            root.path(),
            "assets",
            registry,
            "test",
        )
        .unwrap();
        let (send, done) = mpsc::channel();
        let ready = Arc::new(Barrier::new(5));
        let mut workers = Vec::new();
        for _ in 0..4 {
            let (source, send, ready) = (source.clone(), send.clone(), ready.clone());
            workers.push(thread::spawn(move || {
                ready.wait();
                send.send(source.backend().read_asset(ENTRY.parse().unwrap(), None))
                    .unwrap();
            }));
        }
        ready.wait();
        leader.recv_timeout(Duration::from_secs(5)).unwrap();
        release.wait();
        let mut errors = 0;
        for _ in 0..4 {
            match done.recv_timeout(Duration::from_secs(5)).unwrap() {
                Ok(bytes) => assert_eq!(bytes, b"shared"),
                Err(_) => errors += 1,
            }
        }
        for worker in workers {
            worker.join().unwrap();
        }
        assert_eq!(errors, usize::from(failure.is_some()));
        assert_eq!(calls.load(Ordering::Relaxed), 1 + errors);
    }
}

#[cfg(feature = "cook")]
#[test]
fn preview_import_bypasses_contended_disk_cache_before_lock_release() {
    use std::{sync::mpsc, thread, time::Duration};

    let directory = project(b"fresh");
    let mut registry = ImporterRegistry::new();
    registry
        .register_adapter(IMPORTER, "1", |bytes, ctx| {
            Ok(ImportedBundle::primary_only(
                ctx.source_id(),
                NpakEntryKind::Raw,
                bytes.to_vec(),
                vec![],
            ))
        })
        .unwrap();
    let root = directory.path();
    let cache = root.join(".nara/cache");
    fs::create_dir_all(&cache).unwrap();
    let lock = fs::File::create(cache.join(".gc.lock")).unwrap();
    lock.lock().unwrap();
    let source =
        RuntimeAssetSource::from_project_dir_with_importers_and_cache(root, "assets", registry)
            .unwrap();
    let (send, done) = mpsc::channel();
    let worker = thread::spawn(move || {
        send.send(source.backend().read_asset(ENTRY.parse().unwrap(), None))
            .unwrap();
    });
    let result = done.recv_timeout(Duration::from_secs(5));
    drop(lock);
    worker.join().unwrap();
    assert_eq!(result.unwrap().unwrap(), b"fresh");
}
