use nara_dev_protocol::editor_ipc::{
    AuthoringConflictKind, AuthoringConflictWire, EditorControlRequest as Request,
    EditorControlResponse as Response, transport::ControlTransport,
};
use nara_project::dev_session::codegen::{
    CodegenError, CodegenFileStatus, CodegenOptions, CodegenProvenance, CodegenWatcherCoalescer,
    run_codegen,
};
use std::{
    fs,
    path::Path,
    thread,
    time::{Duration, Instant},
};

const MANIFEST: &str = "[project]\nname = 'game'\nversion = '0.1.0'\n";
fn project() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("nara.toml"), MANIFEST).unwrap();
    fs::create_dir(dir.path().join("assets")).unwrap();
    dir
}
fn asset(root: &Path, name: &str, id: u32) {
    let path = root.join("assets");
    fs::write(path.join(name), [42]).unwrap();
    let id = format!("68000000-1234-4321-9876-{id:012x}")
        .parse()
        .unwrap();
    let meta = nara_asset_authoring::AssetMeta::generated(id, "nara.raw").unwrap();
    fs::write(path.join(format!("{name}.meta")), meta.as_ron()).unwrap();
}
fn check() -> CodegenOptions {
    CodegenOptions {
        check: true,
        editor_ipc_dir: None,
    }
}

#[test]
fn codegen_typed_constants_are_deterministic_and_idempotent() {
    let dir = project();
    let root = dir.path();
    for (name, id) in [
        ("1-a.txt", 1),
        ("1_a.txt", 2),
        ("1_a.txt_2", 3),
        ("汉字.txt", 4),
    ] {
        asset(root, name, id);
    }
    let initial = run_codegen(root, &check()).unwrap();
    assert!(!initial.in_sync && !root.join("src").exists());
    assert!(
        initial
            .files
            .iter()
            .all(|file| file.status == CodegenFileStatus::OutOfDate)
    );
    let first = run_codegen(root, &Default::default()).unwrap();
    assert_eq!(
        (
            first.written_files,
            first.unchanged_files,
            first.coalesced_rebuild_triggers
        ),
        (3, 0, 1)
    );
    assert!(first.in_sync);
    assert_eq!(initial.provenance, first.provenance);
    assert_eq!(first.provenance.generator_version, 1);
    assert_eq!(first.provenance.output_digest.len(), 64);
    let generated = root.join("src/generated");
    let assets = fs::read_to_string(generated.join("assets.rs")).unwrap();
    let index = fs::read_to_string(generated.join("mod.rs")).unwrap();
    assert!(!assets.contains("::uuid"));
    fs::write(
        root.join("src/lib.rs"),
        r#"
extern crate self as nara;
pub mod core {
    pub struct AssetId(pub [u8; 16]);
    impl AssetId {
        pub const fn try_from_bytes(bytes: [u8; 16]) -> Result<Self, ()> { Ok(Self(bytes)) }
    }
}
pub mod generated;
const _: () = assert!(generated::assets::ASSET_ASSETS_1_A_TXT_ID.0[15] == 1);
"#,
    )
    .unwrap();
    let compile = std::process::Command::new("rustc")
        .current_dir(root)
        .args([
            "--edition=2024",
            "--crate-type=lib",
            "--emit=metadata",
            "src/lib.rs",
        ])
        .output()
        .unwrap();
    assert!(
        compile.status.success(),
        "{}",
        String::from_utf8_lossy(&compile.stderr)
    );
    syn::parse_file(&index).unwrap();
    let parsed = syn::parse_file(&assets).unwrap();
    let names: std::collections::BTreeSet<_> = parsed
        .items
        .iter()
        .filter_map(|item| match item {
            syn::Item::Const(c) => Some(c.ident.to_string()),
            _ => None,
        })
        .collect();
    assert_eq!(names.len(), 8);
    assert!(
        assets.contains("assets/1-a.txt")
            && assets.contains("68000000-1234-4321-9876-000000000002")
    );
    assert!(index.contains("pub mod assets;") && index.contains("PROVENANCE_DIGEST"));
    assert_eq!(
        serde_json::from_slice::<CodegenProvenance>(
            &fs::read(generated.join("provenance.json")).unwrap()
        )
        .unwrap(),
        first.provenance
    );
    let mtimes = || {
        first
            .files
            .iter()
            .map(|file| {
                fs::metadata(root.join(&file.path))
                    .unwrap()
                    .modified()
                    .unwrap()
            })
            .collect::<Vec<_>>()
    };
    let before = mtimes();
    let clean = run_codegen(
        root,
        &CodegenOptions {
            check: false,
            editor_ipc_dir: Some(root.join("unreachable")),
        },
    )
    .unwrap();
    assert_eq!(
        (
            clean.written_files,
            clean.unchanged_files,
            clean.coalesced_rebuild_triggers
        ),
        (0, 3, 0)
    );
    assert!(clean.in_sync && run_codegen(root, &check()).unwrap().in_sync);
    assert_eq!(mtimes(), before);
    asset(root, "late.txt", 5);
    let drift = run_codegen(root, &check()).unwrap();
    assert!(!drift.in_sync);
    assert_eq!(
        (drift.written_files, drift.coalesced_rebuild_triggers),
        (0, 0)
    );
    assert_ne!(
        first.provenance.asset_inventory_digest,
        drift.provenance.asset_inventory_digest
    );
    assert_eq!(mtimes(), before);
    assert_eq!(
        fs::read_to_string(generated.join("assets.rs")).unwrap(),
        assets
    );
}

#[test]
fn codegen_contracts_are_canonical_and_never_execute_plugins() {
    let dir = project();
    let root = dir.path();
    let plain = run_codegen(root, &Default::default()).unwrap();
    let manifest = |table: &str| {
        fs::write(
            root.join("nara.toml"),
            format!("{MANIFEST}\n[plugins.external_importers]\n{table}\n"),
        )
        .unwrap()
    };
    manifest("version=1\ntools=[{executable='does-not-exist'}]");
    let drift = run_codegen(root, &check()).unwrap();
    assert!(!drift.in_sync);
    assert_eq!(drift.written_files, 0);
    assert_ne!(
        plain.provenance.plugin_contract_digest,
        drift.provenance.plugin_contract_digest
    );
    assert_eq!(
        drift
            .files
            .iter()
            .filter(|file| file.status == CodegenFileStatus::OutOfDate)
            .count(),
        2
    );
    manifest("tools = [{ executable = 'does-not-exist' }]\nversion = 1");
    let updated = run_codegen(root, &Default::default()).unwrap();
    assert_eq!(updated.written_files, 2);
    assert_eq!(updated.provenance, drift.provenance);
    let schema = root.join(nara_cook::schema::SCHEMA_CACHE_PATH);
    fs::create_dir_all(schema.parent().unwrap()).unwrap();
    fs::write(root.join(".nara/schema-cache.json"), b"ignored").unwrap();
    fs::write(&schema, br#"{"b":2,"a":1}"#).unwrap();
    let cached = run_codegen(root, &Default::default()).unwrap();
    assert_ne!(
        cached.provenance.schema_digest,
        updated.provenance.schema_digest
    );
    fs::write(&schema, br#"{ "a":1, "b":2 }"#).unwrap();
    assert!(run_codegen(root, &check()).unwrap().in_sync);
    fs::write(&schema, br#"{"a":2}"#).unwrap();
    let changed = run_codegen(root, &check()).unwrap();
    assert!(!changed.in_sync);
    assert_ne!(
        cached.provenance.schema_digest,
        changed.provenance.schema_digest
    );
    assert_eq!(
        cached.provenance.plugin_contract_digest,
        changed.provenance.plugin_contract_digest
    );
}

#[test]
fn codegen_watcher_suppresses_only_its_own_writes_in_the_window() {
    let dir = project();
    let root = dir.path();
    let mut watcher = CodegenWatcherCoalescer::new(Duration::from_secs(10));
    let report = watcher.run_codegen(root, &Default::default()).unwrap();
    let repeated = watcher.run_codegen(root, &Default::default()).unwrap();
    assert_eq!(
        (
            report.coalesced_rebuild_triggers,
            repeated.coalesced_rebuild_triggers
        ),
        (1, 0)
    );
    let now = Instant::now();
    for file in &report.files {
        let actual = blake3::hash(&fs::read(root.join(&file.path)).unwrap())
            .to_hex()
            .to_string();
        assert_eq!(actual, file.digest);
        for _ in 0..3 {
            assert!(watcher.suppresses(&file.path, &actual, now));
        }
        assert!(!watcher.suppresses(&file.path, &actual, now + Duration::from_secs(11)));
        for change in [Some("external"), None] {
            watcher.record_batch(std::slice::from_ref(file), now);
            assert!(watcher.observe_event(&file.path, Some(&actual), now));
            assert!(!watcher.observe_event(&file.path, change, now));
            assert!(!watcher.observe_event(&file.path, Some(&actual), now));
        }
        assert!(!watcher.suppresses(&file.path, "external", now));
    }
    let path = root.join("src/generated/mod.rs");
    let mut bytes = fs::read(&path).unwrap();
    bytes[0] = b'!';
    fs::write(path, bytes).unwrap();
    assert_eq!(run_codegen(root, &check()).unwrap().unchanged_files, 2);
    assert_eq!(
        run_codegen(root, &Default::default())
            .unwrap()
            .written_files,
        1
    );
}

#[test]
fn codegen_live_editor_denial_and_raii_release_on_success_and_failure() {
    let dir = project();
    let root = dir.path();
    let runtime = tempfile::tempdir().unwrap();
    let options = CodegenOptions {
        check: false,
        editor_ipc_dir: Some(runtime.path().to_owned()),
    };
    assert!(matches!(
        run_codegen(root, &options),
        Err(CodegenError::Editor(_))
    ));
    assert!(!root.join("src").exists());
    let mut transport = ControlTransport::bind_next(runtime.path(), root).unwrap();
    let conflict = AuthoringConflictWire {
        path: "src/generated/mod.rs".into(),
        kind: AuthoringConflictKind::GeneratedSourceOpen,
        document_id: None,
        detail: "Unsaved document".into(),
    };
    for attempt in 0..3 {
        let mut exchanges = Vec::new();
        let result = thread::scope(|scope| {
            let worker = scope.spawn(|| run_codegen(root, &options));
            let deadline = Instant::now() + Duration::from_secs(10);
            while !worker.is_finished() {
                assert!(Instant::now() < deadline);
                for (envelope, reply) in transport.drain() {
                    let response = match envelope.request {
                        Request::AcquireAuthoringLease {
                            client_id,
                            paths,
                            ttl_ms,
                        } => {
                            assert!(!client_id.is_empty());
                            assert_eq!(
                                paths,
                                [
                                    "src/generated/assets.rs",
                                    "src/generated/mod.rs",
                                    "src/generated/provenance.json"
                                ]
                            );
                            assert!(!root.join("src").exists());
                            exchanges.push("acquire");
                            if attempt == 0 {
                                Response::AuthoringLeaseDenied {
                                    conflicts: vec![conflict.clone()],
                                }
                            } else {
                                if attempt == 1 {
                                    fs::write(root.join("src"), b"blocked").unwrap();
                                } else {
                                    asset(root, "during-grant.txt", 91);
                                }
                                Response::AuthoringLeaseGranted {
                                    lease_id: "grant".into(),
                                    expires_in_ms: ttl_ms,
                                    paths,
                                }
                            }
                        }
                        Request::ReleaseAuthoringLease { lease_id } => {
                            assert_eq!(lease_id, "grant");
                            exchanges.push("release");
                            assert_eq!(
                                root.join("src/generated/provenance.json").is_file(),
                                attempt == 2
                            );
                            Response::AuthoringLeaseReleased {
                                lease_id,
                                released: true,
                            }
                        }
                        _ => panic!("unexpected request"),
                    };
                    reply.send(response);
                }
                thread::yield_now();
            }
            worker.join().unwrap()
        });
        if attempt == 2 {
            let published = result.as_ref().unwrap();
            let fresh = run_codegen(root, &check()).unwrap();
            assert!(fresh.in_sync);
            assert_eq!(published.provenance, fresh.provenance);
            assert!(
                fs::read_to_string(root.join("src/generated/assets.rs"))
                    .unwrap()
                    .contains("during-grant.txt")
            );
            let receipt: CodegenProvenance = serde_json::from_slice(
                &fs::read(root.join("src/generated/provenance.json")).unwrap(),
            )
            .unwrap();
            assert_eq!(receipt, fresh.provenance);
        }
        if attempt == 0 {
            assert!(matches!(result, Err(CodegenError::EditorConflict(ref rows))
                    if rows == std::slice::from_ref(&conflict)));
            assert!(!root.join("src").exists());
            assert_eq!(exchanges, ["acquire"]);
        } else {
            assert_eq!(exchanges, ["acquire", "release"]);
            if attempt == 1 {
                assert!(matches!(result, Err(CodegenError::Io(_))));
                fs::remove_file(root.join("src")).unwrap();
            } else {
                assert_eq!(result.unwrap().written_files, 3);
            }
        }
    }
}

#[test]
fn codegen_rejects_linked_output_directories_and_files_before_writes() {
    #[cfg(unix)]
    use std::os::unix::fs::{symlink as link_dir, symlink as link_file};
    #[cfg(windows)]
    use std::os::windows::fs::{symlink_dir as link_dir, symlink_file as link_file};
    let dir = project();
    let root = dir.path();
    let outside = tempfile::tempdir().unwrap();
    let generated = root.join("src/generated");
    fs::create_dir(root.join("src")).unwrap();
    if let Err(err) = link_dir(outside.path(), &generated) {
        if cfg!(windows) && err.raw_os_error() == Some(1314) {
            return;
        }
        panic!("{err}");
    }
    for options in [check(), CodegenOptions::default()] {
        assert!(run_codegen(root, &options).is_err());
    }
    assert!(fs::read_dir(outside.path()).unwrap().next().is_none());
    #[cfg(windows)]
    fs::remove_dir(&generated).unwrap();
    #[cfg(unix)]
    fs::remove_file(&generated).unwrap();
    fs::create_dir(&generated).unwrap();
    let target = outside.path().join("receipt");
    fs::write(&target, b"untouched").unwrap();
    link_file(&target, generated.join("provenance.json")).unwrap();
    assert!(run_codegen(root, &Default::default()).is_err());
    assert_eq!(fs::read(target).unwrap(), b"untouched");
    assert!(!generated.join("assets.rs").exists());
}

#[test]
fn codegen_respects_manifest_inventory_and_never_discovers_sidecars() {
    let dir = project();
    let root = dir.path();
    asset(root, "visible.bin", 1);
    asset(root, "ignored.bin", 2);
    fs::write(root.join("assets/unclaimed.png"), b"no sidecar").unwrap();
    fs::rename(root.join("assets"), root.join("Content")).unwrap();
    fs::write(
        root.join("nara.toml"),
        format!("{MANIFEST}\n[paths]\nassets='Content'\nignore=['ignored.bin']\n"),
    )
    .unwrap();
    let options = CodegenOptions::default();
    run_codegen(root, &options).unwrap();
    let source = fs::read_to_string(root.join("src/generated/assets.rs")).unwrap();
    assert!(source.contains("Content/visible.bin"));
    assert!(!source.contains("ignored.bin") && !source.contains("unclaimed.png"));
    assert!(!root.join("Content/unclaimed.png.meta").exists());
    fs::write(root.join("Content/visible.bin"), b"changed payload").unwrap();
    assert!(run_codegen(root, &check()).unwrap().in_sync);
}

#[test]
fn authoring_lease_releases_every_chunk_on_drop_or_partial_denial() {
    use nara_project::dev_session::codegen::{AuthoringLease, AuthoringLeaseError};
    let dir = project();
    let runtime = tempfile::tempdir().unwrap();
    let mut transport = ControlTransport::bind_next(runtime.path(), dir.path()).unwrap();
    let mut paths: Vec<_> = (0..513)
        .rev()
        .map(|i| format!("assets/{i:04}.txt"))
        .collect();
    paths.push(paths[0].clone());
    for deny in [false, true] {
        let mut granted = Vec::new();
        let mut released = Vec::new();
        let mut requested = Vec::new();
        thread::scope(|scope| {
            let worker = scope.spawn(|| {
                let result =
                    AuthoringLease::acquire(dir.path(), Some(runtime.path()), "test", &paths);
                if deny {
                    assert!(matches!(result, Err(AuthoringLeaseError::Conflict(_))));
                } else {
                    result.unwrap().unwrap().check().unwrap();
                }
            });
            let deadline = Instant::now() + Duration::from_secs(12);
            while !worker.is_finished() {
                assert!(Instant::now() < deadline);
                for (envelope, reply) in transport.drain() {
                    let response = match envelope.request {
                        Request::AcquireAuthoringLease { paths, ttl_ms, .. } => {
                            assert!((1..=256).contains(&paths.len()));
                            requested.extend(paths.iter().cloned());
                            if deny && requested.len() == 513 {
                                Response::AuthoringLeaseDenied { conflicts: vec![] }
                            } else {
                                let lease_id = format!("batch-{}", granted.len());
                                granted.push(lease_id.clone());
                                Response::AuthoringLeaseGranted {
                                    lease_id,
                                    expires_in_ms: ttl_ms,
                                    paths,
                                }
                            }
                        }
                        Request::ReleaseAuthoringLease { lease_id } => {
                            released.push(lease_id.clone());
                            Response::AuthoringLeaseReleased {
                                lease_id,
                                released: true,
                            }
                        }
                        _ => panic!(),
                    };
                    reply.send(response);
                }
                thread::yield_now();
            }
            worker.join().unwrap();
        });
        assert_eq!(requested.len(), 513);
        assert!(requested.windows(2).all(|pair| pair[0] < pair[1]));
        assert_eq!(granted.len(), if deny { 2 } else { 3 });
        assert_eq!(released, granted);
    }
}
