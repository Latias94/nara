#[cfg(any(feature = "ai", feature = "gameplay"))]
use super::response::read_product_file;
use super::response::{admit_payload, resolve_product_kind, validate_bundle_internal_graph};
use super::staging::source_basename;
use super::*;
#[cfg(feature = "baozi-importer")]
use nara_asset::AssetMeta;
use nara_asset::{ImportedProduct, image::ImageAsset, model::ModelAsset};

fn test_spec(executable: &str) -> ExternalToolSpec {
    ExternalToolSpec {
        tool_id: "vendor.text".into(),
        executable: PathBuf::from(executable),
        args: vec![],
        extensions: vec!["txt".into()],
        version: "v1".into(),
        content_digest: None,
        timeout_ms: 1000,
        max_stdout_bytes: 128,
        max_stderr_bytes: 128,
    }
}

#[test]
fn explicit_scratch_directory_contains_the_snapshot_until_drop() {
    let root = tempfile::tempdir().unwrap();
    fs::write(root.path().join("tool"), b"tool").unwrap();
    let spec = test_spec("tool");
    let scratch = root.path().join("staging");
    let bridge = ExternalImporterBridge::new(root.path(), &spec, ProjectTrust::Trusted)
        .unwrap()
        .with_scratch_dir(&scratch);
    let bin_snapshot = bridge.snapshot_executable().to_path_buf();
    assert!(bin_snapshot.is_file());
    let work = bridge.stage("story.txt", b"hello").unwrap();
    let path = work.path().to_owned();
    assert_eq!(path.parent(), Some(scratch.as_path()));
    assert_eq!(fs::read(path.join("in/story.txt")).unwrap(), b"hello");
    assert!(path.join("out").is_dir());
    drop(work);
    assert!(!path.exists());
    assert!(scratch.is_dir());
    drop(bridge);
    assert!(!bin_snapshot.exists());
}

#[test]
fn snapshot_name_is_one_portable_component() {
    for name in [
        "",
        ".",
        "..",
        r"..\evil",
        "a/b",
        "a:b",
        "a\0b",
        "a\u{85}b",
        "CON",
        "aux",
        "PRN",
        "COM1",
        "lpt9",
        "NUL.bad:ext",
    ] {
        assert_eq!(source_basename(name), "source", "{name:?}");
    }
    for name in [
        "NUL.dialogue",
        "Com9.DIALOGUE",
        r"..\evil.dialogue",
        "a/b.dialogue",
        "lpt1 .dialogue",
    ] {
        assert_eq!(source_basename(name), "source.dialogue", "{name:?}");
    }
    for name in ["Story.DIALOGUE", "story.en.dialogue", "com10.txt"] {
        assert_eq!(source_basename(name), name);
    }
}

#[test]
fn normalized_extensions_are_shared_across_bridges() {
    fn assert_traits<T: Send + Sync + Clone>() {}
    assert_traits::<ExternalImporterBridge>();
    let first = intern_extensions(vec![".Story.EN".into(), "story.en".into()]).unwrap();
    let second = intern_extensions(vec!["STORY.en".into()]).unwrap();
    assert_eq!(first, ["story.en", "story.en"]);
    assert!(std::ptr::eq(first[0], first[1]));
    assert!(std::ptr::eq(first[0], second[0]));
}

#[test]
fn extension_limits_are_atomic_and_allow_reuse_at_capacity() {
    for (count, width) in [
        (ExtensionTable::MAX_NAMES, 4),
        (ExtensionTable::MAX_BYTES / 128, 128),
    ] {
        let mut table = ExtensionTable::default();
        for i in 0..count - 1 {
            table.intern(vec![format!("{i:0width$}")]).unwrap();
        }
        let last = "x".repeat(width);
        assert!(matches!(
            table.intern(vec![last.clone(), "extra".into()]),
            Err(ExternalToolError::Invalid(_))
        ));
        assert_eq!(table.names.len(), count - 1);
        assert_eq!(table.bytes, (count - 1) * width);
        let pair = table.intern(vec![last.clone(), last.clone()]).unwrap();
        assert!(std::ptr::eq(pair[0], table.intern(vec![last]).unwrap()[0]));
        assert!(matches!(
            table.intern(vec!["extra".into()]),
            Err(ExternalToolError::Invalid(_))
        ));
    }
}

#[test]
fn command_identity_and_executable_bytes_are_cache_inputs() {
    let root = tempfile::tempdir().unwrap();
    let command = root.path().join("text");
    fs::write(&command, b"one").unwrap();
    let mut spec = test_spec("text");
    let fingerprint = |s: &ExternalToolSpec| {
        ExternalImporterBridge::new(root.path(), s, ProjectTrust::Trusted)
            .unwrap()
            .version()
            .to_owned()
    };
    let original = fingerprint(&spec);
    assert_eq!(original, fingerprint(&spec));
    fs::write(&command, b"two").unwrap();
    let changed = fingerprint(&spec);
    assert_ne!(original, changed);
    spec.args = vec!["--optimize".into()];
    let optimized = fingerprint(&spec);
    assert_ne!(changed, optimized);
    spec.tool_id = "vendor.other".into();
    assert_ne!(optimized, fingerprint(&spec));
    spec.extensions = vec!["bad..extension".into()];
    assert!(matches!(
        ExternalImporterBridge::new(root.path(), &spec, ProjectTrust::Trusted),
        Err(ExternalToolError::Invalid(_))
    ));
}

#[test]
fn mandatory_binary_blake3_rejects_digest_mismatch_before_registration() {
    let root = tempfile::tempdir().unwrap();
    fs::write(root.path().join("tool"), b"actual-bytes").unwrap();
    let actual = blake3::hash(b"actual-bytes").to_hex().to_string();
    let wrong = blake3::hash(b"other-bytes").to_hex().to_string();

    let mut spec = test_spec("tool");
    spec.content_digest = Some(wrong.clone());
    let err = ExternalImporterBridge::new(root.path(), &spec, ProjectTrust::Trusted)
        .err()
        .unwrap();
    assert!(
        matches!(
            err,
            ExternalToolError::BinaryDigestMismatch {
                ref tool_id,
                ref expected,
                actual: ref found,
            } if tool_id == "vendor.text" && expected == &wrong && found == &actual
        ),
        "unexpected error: {err:?}"
    );

    spec.content_digest = Some(actual.clone());
    let bridge = ExternalImporterBridge::new(root.path(), &spec, ProjectTrust::Trusted).unwrap();
    assert_eq!(bridge.binary_blake3(), actual);
}

#[test]
fn product_kind_resolution_accepts_builtins_and_namespaced_customs_only() {
    assert_eq!(resolve_product_kind("raw").unwrap(), NpakEntryKind::Raw);
    assert_eq!(resolve_product_kind("image").unwrap(), NpakEntryKind::Image);
    assert_eq!(
        resolve_product_kind("dialogue").unwrap(),
        NpakEntryKind::Dialogue
    );
    assert_eq!(
        resolve_product_kind("studio.dialogue.v1").unwrap(),
        NpakEntryKind::custom("studio.dialogue.v1").unwrap()
    );
    for invalid in ["imge", "raw2", "msh", "custom", "Raw", "studio..bad"] {
        assert!(
            matches!(
                resolve_product_kind(invalid),
                Err(ExternalToolError::InvalidProductKind { .. })
            ),
            "expected InvalidProductKind for {invalid:?}"
        );
    }
}

#[cfg(all(feature = "2d", not(feature = "3d")))]
#[test]
fn flat_registry_excludes_graph_importers_and_external_vfx() {
    let product = AssetProductRef::primary("0193a100-1111-7000-8000-000000000001".parse().unwrap());
    assert!(matches!(
        resolve_product_kind("vfx_effect3d"),
        Err(ExternalToolError::InvalidProductKind { .. })
    ));
    assert!(matches!(
        admit_payload(product, NpakEntryKind::VfxEffect3d, &[], &[]),
        Err(ExternalToolError::InvalidProductKind { .. })
    ));
}

#[cfg(all(feature = "2d", feature = "3d"))]
#[test]
fn external_navigation_requires_a_complete_hodxbn_frame_of_the_declared_dimension() {
    use nara_core::Vec2;
    let product = AssetProductRef::primary("0193a100-1111-7000-8000-000000000001".parse().unwrap());
    let mesh =
        nara_nav::NavMesh2dAsset::new(vec![Vec2::ZERO, Vec2::X, Vec2::Y], vec![[0, 1, 2]]).unwrap();
    let mut bytes = mesh.to_cooked();
    let validate = |kind, data: &[u8]| admit_payload(product, kind, data, &[]);
    assert!(
        validate(NpakEntryKind::NavMesh2d, &bytes)
            .unwrap()
            .refs
            .all()
            .next()
            .is_none()
    );
    assert!(validate(NpakEntryKind::NavMesh3d, &bytes).is_err());
    assert!(validate(NpakEntryKind::NavMesh2d, &bytes[..bytes.len() - 1]).is_err());
    bytes.push(0);
    assert!(validate(NpakEntryKind::NavMesh2d, &bytes).is_err());
}

#[cfg(feature = "ai")]
#[test]
fn external_ai_products_never_admit_dev_symbols() {
    use crate::ai::{AiCookMode, FIXTURE, compile};
    let product = AssetProductRef::primary("0193a100-1111-7000-8000-000000000001".parse().unwrap());
    let validate = |mode| {
        let (bytes, _) = compile(FIXTURE, mode).unwrap();
        admit_payload(product, NpakEntryKind::AiBundle, &bytes, &[])
    };
    assert!(
        validate(AiCookMode::Shipping)
            .unwrap()
            .refs
            .all()
            .next()
            .is_none()
    );
    assert!(
        matches!(validate(AiCookMode::DevelopmentWithSymbols),Err(ExternalToolError::InvalidProductPayload{reason,..}) if reason.contains("DEBUG_SYMBOLS"))
    );
}

#[test]
fn external_gameplay_requires_feature_and_bounded_product_files() {
    #[cfg(not(feature = "gameplay"))]
    assert!(matches!(
        resolve_product_kind("gameplay"),
        Err(ExternalToolError::InvalidProductKind { .. })
    ));
    #[cfg(feature = "gameplay")]
    {
        use std::io::Seek;
        let kind = resolve_product_kind("gameplay").unwrap();
        let limit = nara_gameplay::GameplayLimits::MAX.max_cooked_bytes;
        for (len, remaining) in [(limit + 1, MAX_BUNDLE), (513, 512)] {
            let mut file = tempfile::tempfile().unwrap();
            file.set_len(len as u64).unwrap();
            let error = read_product_file(&mut file, kind, remaining).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::FileTooLarge);
            assert_eq!(file.stream_position().unwrap(), 0);
        }
    }
}

#[cfg(feature = "ai")]
#[test]
fn oversized_ai_product_is_rejected_before_reading() {
    use std::io::Seek;
    let kind = resolve_product_kind("ai_bundle").unwrap();
    for (len, remaining) in [(crate::AI_BUNDLE_MAX_BYTES + 1, MAX_BUNDLE), (513, 512)] {
        let mut file = tempfile::tempfile().unwrap();
        file.set_len(len as u64).unwrap();
        let err = read_product_file(&mut file, kind, remaining).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::FileTooLarge);
        assert_eq!(file.stream_position().unwrap(), 0);
    }
}

#[test]
fn ai_bundle_requires_validation_before_external_delivery() {
    let product = AssetProductRef::primary("0193a100-1111-7000-8000-000000000001".parse().unwrap());
    let kind = NpakEntryKind::AiBundle;
    #[cfg(feature = "ai")]
    assert_eq!(resolve_product_kind("ai_bundle").unwrap(), kind);
    #[cfg(not(feature = "ai"))]
    assert!(matches!(
        resolve_product_kind("ai_bundle"),
        Err(ExternalToolError::InvalidProductKind { .. })
    ));
    assert!(matches!(
        admit_payload(product, kind, b"invalid", &[]),
        Err(ExternalToolError::InvalidProductKind { .. }
            | ExternalToolError::InvalidProductPayload { .. })
    ));
}

#[test]
fn builtin_payload_validation_rejects_corrupt_nimg() {
    let product = AssetProductRef::primary("0193a100-1111-7000-8000-000000000001".parse().unwrap());
    assert!(matches!(
        admit_payload(product, NpakEntryKind::Image, b"not-a-valid-nimg", &[]),
        Err(ExternalToolError::InvalidProductPayload {
            kind: NpakEntryKind::Image,
            ..
        })
    ));
    let valid_nimg = ImageAsset::new(
        nara_asset::image::ImageExtent {
            width: 1,
            height: 1,
        },
        nara_asset::image::ImageFormat::Rgba8,
        nara_asset::image::ImageColorSpace::Srgb,
        vec![255, 0, 0, 255],
    )
    .unwrap()
    .encode_cooked()
    .unwrap();
    admit_payload(product, NpakEntryKind::Image, &valid_nimg, &[]).unwrap();
}

#[test]
fn new_with_scratch_dir_places_executable_snapshot_inside_scratch_dir() {
    let root = tempfile::tempdir().unwrap();
    fs::write(root.path().join("tool"), b"tool-bytes").unwrap();
    let spec = test_spec("tool");
    let scratch = root.path().join("custom-scratch");
    let bridge = ExternalImporterBridge::new_with_scratch_dir(
        root.path(),
        &spec,
        ProjectTrust::Trusted,
        Some(&scratch),
    )
    .unwrap();
    let bin_snapshot = bridge.snapshot_executable().to_path_buf();
    assert!(bin_snapshot.is_file());
    let scratch = CanonicalPath::resolve_existing(&scratch).unwrap();
    let parent = bin_snapshot.parent().and_then(Path::parent).unwrap();
    assert!(scratch.same_as(&CanonicalPath::resolve_existing(parent).unwrap()));
    let work = bridge.stage("story.txt", b"hello").unwrap();
    let parent = work.path().parent().unwrap();
    assert!(scratch.same_as(&CanonicalPath::resolve_existing(parent).unwrap()));
    drop(work);
    drop(bridge);
    assert!(!bin_snapshot.exists());
}

#[test]
fn open_verified_executable_walks_absolute_and_parent_relative_paths_via_safedir() {
    let outer = tempfile::tempdir().unwrap();
    let project = outer.path().join("proj");
    let sibling = outer.path().join("tools");
    fs::create_dir_all(&project).unwrap();
    fs::create_dir_all(&sibling).unwrap();
    let tool_path = sibling.join("helper.bin");
    fs::write(&tool_path, b"verified-tool-body").unwrap();
    let expected_hash = blake3::hash(b"verified-tool-body").to_hex().to_string();

    // Parent-relative path (`../tools/helper.bin`).
    let rel_spec = test_spec("../tools/helper.bin");
    let rel_bridge =
        ExternalImporterBridge::new(&project, &rel_spec, ProjectTrust::Trusted).unwrap();
    assert_eq!(rel_bridge.binary_blake3(), expected_hash);

    // Absolute non-canonical path.
    let mut abs_spec = test_spec("unused");
    abs_spec.executable = tool_path.clone();
    let abs_bridge =
        ExternalImporterBridge::new(&project, &abs_spec, ProjectTrust::Trusted).unwrap();
    assert_eq!(abs_bridge.binary_blake3(), expected_hash);

    // Absolute canonical/verbatim path.
    let mut canon_spec = test_spec("unused");
    canon_spec.executable = tool_path.canonicalize().unwrap();
    let canon_bridge =
        ExternalImporterBridge::new(&project, &canon_spec, ProjectTrust::Trusted).unwrap();
    assert_eq!(canon_bridge.binary_blake3(), expected_hash);
}

#[test]
fn embedded_dependencies_reject_self_loop_and_intra_bundle_cycle_before_nic1() {
    use nara_content::table::DataTableSource;

    let id: nara_core::AssetId = "0193a100-1111-7000-8000-000000000051".parse().unwrap();
    let primary = AssetProductRef::primary(id);
    let sub = AssetProductRef::named(id, "sub").unwrap();

    // Embedded self-loop: DataTable referencing its own primary UUID.
    let self_table = DataTableSource::from_ron(&format!(
        r#"(
            version: 1,
            table_id: "self_loop",
            primary_key: "id",
            columns: [(name: "id", kind: String), (name: "target", kind: AssetRef)],
            rows: [{{"id": "r1", "target": "{id}"}}],
        )"#
    ))
    .unwrap()
    .into_table()
    .encode_cooked()
    .unwrap();
    let embedded = admit_payload(primary, NpakEntryKind::DataTable, &self_table, &[]).unwrap();
    assert!(embedded.refs.deferred.contains(&primary));

    // Intra-bundle cycle via embedded Material2d -> A#sub (wait: Material2d uses primary IDs,
    // so test with Model -> A#sub (embedded mesh) and A#sub -> A (explicit product_dependencies)).
    let model_bytes = ModelAsset::new(vec![nara_asset::model::ModelNode {
        id: "0193a100-1111-7000-8000-000000000052".parse().unwrap(),
        name: "root".into(),
        parent: None,
        local_transform: nara_core::Affine3A::IDENTITY,
        primitives: vec![nara_asset::model::ModelPrimitive {
            mesh: sub,
            material: None,
        }],
        skin: None,
        morph_weights: None,
        camera: None,
        light: None,
    }])
    .unwrap()
    .encode_cooked()
    .unwrap();
    let model_embedded = admit_payload(primary, NpakEntryKind::Model, &model_bytes, &[]).unwrap();
    assert!(
        model_embedded
            .refs
            .required_typed
            .contains(&(sub, NpakEntryKind::Mesh))
    );
    let bundle = ImportedBundle::new(
        ImportedProduct::new(primary, NpakEntryKind::Model, model_bytes, vec![]),
        vec![ImportedProduct::new(
            sub,
            NpakEntryKind::Raw,
            b"sub".to_vec(),
            vec![primary],
        )],
    )
    .unwrap();
    let mut embedded_map = BTreeMap::new();
    embedded_map.insert(primary, model_embedded);
    let err = validate_bundle_internal_graph(&bundle, &embedded_map).unwrap_err();
    assert!(
        matches!(err, ExternalToolError::Invalid(ref msg) if msg.contains("product dependency cycle")),
        "expected intra-bundle embedded cycle error, got {err:?}"
    );
}

#[cfg(feature = "baozi-importer")]
#[test]
fn admission_checks_pose_database_clip_count_and_hot_clips() {
    let id: nara_core::AssetId = "0193a100-1111-7000-8000-000000000061".parse().unwrap();
    let db_ref = AssetProductRef::primary(id);
    let hot_a = AssetProductRef::named(id, "hot_a").unwrap();
    let hot_b = AssetProductRef::named(id, "hot_b").unwrap();

    let glb = include_bytes!("../../tests/fixtures/baozi_extended/RiggedSimple/RiggedSimple.glb");
    let meta = AssetMeta::from_ron(format!(
        r#"AssetMeta(id: "{id}", importer: "nara.baozi", settings: ())"#
    ))
    .unwrap();
    let path = nara_asset::AssetSourcePath::new("assets/rigged.glb").unwrap();
    let ctx = ImportContext::new(&meta, "test").with_source_path(&path);
    let cooked_pose = nara_import_baozi::cook_pose_database(glb, &ctx, None).unwrap();
    let raw_pdb0 = cooked_pose.database_product.bytes;
    let npdb = nara_animation::PoseDatabaseAsset::from_bytes(raw_pdb0.clone())
        .unwrap()
        .with_hot_clips(vec![hot_a])
        .unwrap()
        .encode_cooked()
        .unwrap();

    // Bare PDB0 with missing hot clip dependency is rejected before NIC1.
    assert!(matches!(
        admit_payload(db_ref, NpakEntryKind::PoseDatabase, &raw_pdb0, &[]),
        Err(ExternalToolError::InvalidProductPayload {
            kind: NpakEntryKind::PoseDatabase,
            ..
        })
    ));
    // Bare PDB0 with matching hot clip dependency succeeds and returns it.
    assert_eq!(
        admit_payload(db_ref, NpakEntryKind::PoseDatabase, &raw_pdb0, &[hot_a])
            .unwrap()
            .refs
            .required_typed,
        vec![(hot_a, NpakEntryKind::SkeletalClip)]
    );
    // NPDB with conflicting product_dependencies is rejected before NIC1.
    assert!(matches!(
        admit_payload(db_ref, NpakEntryKind::PoseDatabase, &npdb, &[hot_b]),
        Err(ExternalToolError::InvalidProductPayload {
            kind: NpakEntryKind::PoseDatabase,
            ..
        })
    ));
    // NPDB with empty or matching product_dependencies succeeds and extracts hot_clips.
    assert_eq!(
        admit_payload(db_ref, NpakEntryKind::PoseDatabase, &npdb, &[])
            .unwrap()
            .refs
            .required_typed,
        vec![(hot_a, NpakEntryKind::SkeletalClip)]
    );
    assert_eq!(
        admit_payload(db_ref, NpakEntryKind::PoseDatabase, &npdb, &[hot_a])
            .unwrap()
            .refs
            .required_typed,
        vec![(hot_a, NpakEntryKind::SkeletalClip)]
    );
}

#[cfg(unix)]
#[test]
fn both_staging_paths_reject_linked_scratch_ancestors() {
    let root = tempfile::tempdir().unwrap();
    let target = tempfile::tempdir().unwrap();
    fs::write(root.path().join("tool"), b"tool").unwrap();
    let link = root.path().join("link");
    std::os::unix::fs::symlink(target.path(), &link).unwrap();
    let scratch = link.join("nested");
    let spec = test_spec("tool");
    assert!(
        ExternalImporterBridge::new_with_scratch_dir(
            root.path(),
            &spec,
            ProjectTrust::Trusted,
            Some(&scratch),
        )
        .is_err()
    );
    let bridge = ExternalImporterBridge::new(root.path(), &spec, ProjectTrust::Trusted)
        .unwrap()
        .with_scratch_dir(scratch);
    assert!(bridge.stage("entry.txt", b"test").is_err());
    assert!(fs::read_dir(target.path()).unwrap().next().is_none());
}

#[test]
fn failed_snapshot_removes_partial_executable() {
    let root = tempfile::tempdir().unwrap();
    let scratch = tempfile::tempdir().unwrap();
    fs::write(root.path().join("tool"), b"tool").unwrap();
    let mut spec = test_spec("tool");
    spec.content_digest = Some("0".repeat(64));
    assert!(matches!(
        ExternalImporterBridge::new_with_scratch_dir(
            root.path(),
            &spec,
            ProjectTrust::Trusted,
            Some(scratch.path()),
        ),
        Err(ExternalToolError::BinaryDigestMismatch { .. })
    ));
    assert!(fs::read_dir(scratch.path()).unwrap().next().is_none());
}

#[test]
fn diagnostic_snapshots_are_independent_of_tool_completion_order() {
    let run = ToolRun::default();
    let first = Diagnostic::error("a", "import", "first");
    let last = Diagnostic::error("z", "import", "last");
    run.diagnostics
        .append(vec![last.clone(), first.clone()])
        .unwrap();
    assert_eq!(run.diagnostics(), [first, last]);
}

#[test]
fn same_bundle_typed_links_reject_raw_sheets_before_nic1() {
    let id = "0193a100-1111-7000-8000-000000000051".parse().unwrap();
    let primary = AssetProductRef::primary(id);
    let sheet = AssetProductRef::named(id, "sheet").unwrap();
    let bytes = crate::import_2d::import_aseprite_json(
        br#"{
        "frames":[{"filename":"walk","frame":{"x":0,"y":0,"w":2,"h":2},"duration":50}],
        "meta":{"size":{"w":2,"h":2}}
    }"#,
    )
    .unwrap()
    .animation
    .encode_cooked()
    .unwrap();
    let kind = NpakEntryKind::SpriteAnimation;
    let evidence = admit_payload(primary, kind, &bytes, &[sheet]).unwrap();
    let bundle = ImportedBundle::new(
        ImportedProduct::new(primary, kind, bytes, vec![sheet]),
        vec![ImportedProduct::new(
            sheet,
            NpakEntryKind::Raw,
            vec![1],
            vec![],
        )],
    )
    .unwrap();
    let mut links = BTreeMap::from([(primary, evidence)]);
    for deferred in [false, true] {
        if deferred {
            let refs = &mut links.get_mut(&primary).unwrap().refs;
            refs.deferred_typed.append(&mut refs.required_typed);
        }
        assert!(matches!(
            validate_bundle_internal_graph(&bundle, &links),
            Err(ExternalToolError::InvalidProductPayload { product, reason, .. })
                if product == primary && reason.contains("Image") && reason.contains("Raw")
        ));
    }
}

#[test]
fn poisoned_diagnostics_never_publish_a_partial_batch() {
    let log = ToolDiagnostics::default();
    let writer = log.clone();
    let panic = std::panic::catch_unwind(|| {
        let mut messages = writer.0.lock().unwrap();
        messages.push(Diagnostic::warning("partial", "import", "incomplete"));
        panic!("interrupted diagnostic batch");
    });
    assert!(panic.is_err());
    let snapshot = log.snapshot();
    assert_eq!(snapshot.len(), 1);
    assert_eq!(snapshot[0].code, "external_importer.diagnostics_poisoned");
    assert!(!crate::diagnostics::diagnostics_ok(&snapshot));
    assert!(log.append(vec![]).is_err());
    assert_eq!(writer.snapshot(), snapshot);
}
