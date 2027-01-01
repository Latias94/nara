use nara_asset::{
    AssetId, AssetMeta, AssetProductRef, AssetSourcePath, ImportContext, NpakEntryKind,
    cooked::{NpakArchive, NpakCompression},
    image::{ImageAsset, ImageColorSpace, ImageExtent, ImageFormat},
};
use nara_cook::{
    check::{CheckOptions, apply_safe_fixes, check_project, check_project_interruptible},
    delivery::{
        DeliveryError, cook_project, verify_bake_archive, verify_delivery_archive_interruptible,
    },
    external_importer::{ExternalImporterBridge, ExternalToolError},
    process::ToolWaitError,
    source::{Cancelled, Inspection, InspectionMode, inspection_catalog_with_cache},
};
use nara_dev_protocol::external_tool::*;
use nara_project::workflow::{
    AuthoringSession, ProjectTrust, diagnostics::Diagnostic, external_importers,
    inspect::inspect_asset,
};
use std::{fs, path::Path};

use super::stub::Stub;

const ID: &str = "0193a100-1111-7000-8000-000000000001";
const ID_B: &str = "0193a100-1111-7000-8000-000000000002";
const ID_C: &str = "0193a100-1111-7000-8000-000000000003";
const ID_RAW: &str = "0193a100-1111-7000-8000-000000000004";

fn spec(root: &Path) -> ExternalToolSpec {
    ExternalToolSpec {
        tool_id: "studio.dialogue".into(),
        executable: format!("helper{}", std::env::consts::EXE_SUFFIX).into(),
        args: vec![root.display().to_string(), "ok".into()],
        extensions: vec!["dialogue".into()],
        version: "v1".into(),
        content_digest: None,
        timeout_ms: 10_000,
        max_stdout_bytes: 8192,
        max_stderr_bytes: 8192,
    }
}

fn manifest_with_assets(root: &Path, spec: &ExternalToolSpec, assets: &[&str]) {
    let tool = toml::to_string(spec).unwrap();
    let list = assets
        .iter()
        .map(|id| format!("'{id}'"))
        .collect::<Vec<_>>()
        .join(", ");
    let contents = format!(
        r#"[project]
name = 'Dialogue'
version = '0.1.0'
[delivery]
assets = [{list}]
[plugins.unrelated]
keep = 42
[[plugins.external_importers.tools]]
{tool}"#
    );
    fs::write(root.join("nara.toml"), contents).unwrap();
}

fn manifest(root: &Path, spec: &ExternalToolSpec) {
    manifest_with_assets(root, spec, &[ID]);
}

fn write_response_file(path: &Path, reply: &ExternalImporterResponse) {
    fs::write(path, serde_json::to_vec(reply).unwrap()).unwrap();
}

fn response(root: &Path, path: &str, fingerprint: &str) {
    let reply = ExternalImporterResponse {
        protocol_version: EXTERNAL_IMPORTER_PROTOCOL_VERSION,
        status: ExternalToolStatus::Ok,
        products: vec![ExternalProducedProduct {
            path: path.into(),
            kind: "studio.dialogue.v1".into(),
            name: None,
            product_dependencies: vec![],
            compression: ExternalProductCompression::Auto,
        }],
        dependencies: vec![],
        diagnostics: vec![ExternalToolDiagnostic {
            level: ExternalDiagnosticLevel::Warning,
            code: "studio.line".into(),
            message: "check length".into(),
        }],
        tool_fingerprint: fingerprint.into(),
    };
    write_response_file(&root.join("response"), &reply);
}

fn calls(root: &Path) -> usize {
    let log = root.join("calls");
    let file = fs::File::open(root.join("active.lock")).unwrap();
    file.try_lock()
        .expect("the child must be reaped before returning");
    let paths = fs::read_to_string(log).unwrap();
    for path in paths.lines() {
        assert!(!Path::new(path).exists(), "work directory leaked: {path}");
    }
    paths.lines().count()
}

const SOURCE: &str = include_str!("external_tools/helper.rs");
static V1: Stub = Stub::new(SOURCE, &["--check-cfg=cfg(tool_v2)"]);
static V2: Stub = Stub::new(SOURCE, &["--check-cfg=cfg(tool_v2)", "--cfg", "tool_v2"]);

fn project(root: &Path) -> ExternalToolSpec {
    let spec = spec(root);
    fs::create_dir(root.join("assets")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='story'\nversion='0.1.0'\n",
    )
    .unwrap();
    fs::write(root.join("assets/story.dialogue"), b"Welcome!").unwrap();
    fs::write(
        root.join("assets/story.dialogue.meta"),
        format!(r#"AssetMeta(id:"{ID}",importer:"studio.dialogue",settings:())"#),
    )
    .unwrap();
    manifest(root, &spec);
    response(root, "result.bin", "v1");
    spec
}

fn has_nic1_entries(root: &Path) -> bool {
    fs::read_dir(nara_core::ProjectWorkspaceLayout::new(root).import_cache_dir())
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .any(|entry| fs::read(entry.path()).is_ok_and(|b| b.starts_with(b"NIC1")))
}

#[test]
fn trust_precedes_tool_lookup_and_plugin_settings_cannot_elevate() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let spec = project(root);
    assert!(matches!(
        ExternalImporterBridge::new(root, &spec, ProjectTrust::Untrusted),
        Err(ExternalToolError::UntrustedExternalTool)
    ));
    let error = AuthoringSession::open(root).err().unwrap();
    assert_eq!(
        Diagnostic::from(&error).code,
        "nara.manifest.untrusted_external_tool"
    );
    let mut contents = fs::read_to_string(root.join("nara.toml")).unwrap();
    contents.push_str("trusted=true\n");
    fs::write(root.join("nara.toml"), contents).unwrap();
    assert!(AuthoringSession::open_with_trust(root, ProjectTrust::Trusted).is_err());
    assert!(!root.join("calls").exists());
}

#[test]
fn untrusted_and_metadata_only_inspection_never_spawn_helper() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let spec = project(root);
    V1.install(root.join(&spec.executable));

    // Untrusted cook never spawns.
    assert!(cook_project(root, ProjectTrust::Untrusted, || false, |_| {}).is_err());
    assert!(!root.join("calls").exists());

    // Metadata-only open + inspection never registers or spawns external tools.
    let session = AuthoringSession::open_metadata_only(root).unwrap();
    assert!(session.is_metadata_only());
    assert!(session.external_importers_skipped());
    let index = Inspection::open_metadata_only(root).unwrap();
    let _report = index
        .inspect_dependencies(
            session.manifest().delivery.as_ref(),
            &[],
            None,
            InspectionMode::MetadataOnly,
            &mut || false,
        )
        .unwrap();
    assert!(
        !root.join("calls").exists(),
        "MetadataOnly inspection must never execute external importers"
    );
}

#[test]
fn binary_digest_mismatch_rejects_before_spawn_and_binary_swap_invalidates_nic1() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let mut spec = project(root);
    V1.install(root.join(&spec.executable));

    let actual_v1 = blake3::hash(&fs::read(root.join(&spec.executable)).unwrap())
        .to_hex()
        .to_string();
    let wrong_digest = blake3::hash(b"wrong-binary-contents").to_hex().to_string();

    // 1. Non-64-hex content_digest rejected before spawn.
    spec.content_digest = Some("revision-3".into());
    assert!(matches!(
        ExternalImporterBridge::new(root, &spec, ProjectTrust::Trusted),
        Err(ExternalToolError::Invalid(_))
    ));
    assert!(!root.join("calls").exists());

    // 2. Valid 64-hex content_digest that does not match actual binary BLAKE3 -> rejected BEFORE spawn.
    spec.content_digest = Some(wrong_digest.clone());
    manifest(root, &spec);
    assert!(matches!(
        ExternalImporterBridge::new(root, &spec, ProjectTrust::Trusted),
        Err(ExternalToolError::BinaryDigestMismatch {
            ref tool_id,
            ref expected,
            ref actual,
        }) if tool_id == "studio.dialogue" && expected == &wrong_digest && actual == &actual_v1
    ));
    assert!(cook_project(root, ProjectTrust::Trusted, || false, |_| {}).is_err());
    assert!(
        !root.join("calls").exists(),
        "mismatched binary digest must fail before spawning the helper"
    );

    // 3. Unpinned cook (content_digest: None) hashes binary into NIC1, runs from private snapshot,
    //    hits cache on unchanged binary, and misses automatically when binary changes on disk!
    spec.content_digest = None;
    manifest(root, &spec);
    let first = cook_project(root, ProjectTrust::Trusted, || false, |_| {}).unwrap();
    assert_eq!(
        (first.cache_hits, first.cache_misses, calls(root)),
        (0, 1, 1)
    );
    let exes = fs::read_to_string(root.join("exes")).unwrap();
    let first_exe = Path::new(exes.lines().next().unwrap());
    assert_ne!(
        first_exe.canonicalize().ok(),
        root.join(&spec.executable).canonicalize().ok(),
        "helper must execute from the host-managed private snapshot, not the live project binary"
    );
    assert!(
        !first_exe.exists(),
        "host-managed executable snapshot must be cleaned up on drop: {}",
        first_exe.display()
    );

    let warm = cook_project(root, ProjectTrust::Trusted, || false, |_| {}).unwrap();
    assert_eq!((warm.cache_hits, warm.cache_misses, calls(root)), (1, 0, 1));

    // Hold an open bridge pinned to v1, then swap the on-disk binary to v2!
    let pinned_bridge = ExternalImporterBridge::new(root, &spec, ProjectTrust::Trusted).unwrap();
    let snapshot_path = pinned_bridge.snapshot_executable().to_path_buf();
    assert!(snapshot_path.is_file());
    assert_eq!(pinned_bridge.binary_blake3(), actual_v1);

    V2.install(root.join(&spec.executable));
    let actual_v2 = blake3::hash(&fs::read(root.join(&spec.executable)).unwrap())
        .to_hex()
        .to_string();
    assert_ne!(actual_v1, actual_v2);

    // Invoking the ALREADY-CREATED bridge still executes the frozen v1 snapshot, NOT the swapped v2 binary!
    let meta = AssetMeta::from_ron(format!(
        r#"AssetMeta(id:"{ID}",importer:"studio.dialogue",settings:())"#,
    ))
    .unwrap();
    let context = ImportContext::new(&meta, "host");
    pinned_bridge.import_checked(b"Welcome!", &context).unwrap();
    let builds = fs::read_to_string(root.join("builds")).unwrap();
    assert_eq!(
        builds.lines().collect::<Vec<_>>(),
        vec!["v1", "v1"],
        "existing session bridge must remain pinned to its verified v1 snapshot"
    );
    drop(pinned_bridge);
    assert!(!snapshot_path.exists(), "snapshot leaked after bridge drop");

    // Opening a fresh cook_project picks up v2's new actual_binary_blake3 -> automatic NIC1 cache miss!
    let recooked = cook_project(root, ProjectTrust::Trusted, || false, |_| {}).unwrap();
    assert_eq!((recooked.cache_hits, recooked.cache_misses), (0, 1));
    let builds = fs::read_to_string(root.join("builds")).unwrap();
    assert_eq!(builds.lines().collect::<Vec<_>>(), vec!["v1", "v1", "v2"]);

    // Second cook with unchanged v2 hits NIC1 cache.
    let warm_v2 = cook_project(root, ProjectTrust::Trusted, || false, |_| {}).unwrap();
    assert_eq!((warm_v2.cache_hits, warm_v2.cache_misses), (1, 0));
}

#[test]
fn executable_link_traversal_is_rejected_before_registration() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let mut spec = project(root);
    fs::create_dir(root.join("real_bin")).unwrap();
    let real_exe = Path::new("real_bin").join(format!("helper{}", std::env::consts::EXE_SUFFIX));
    V1.install(root.join(&real_exe));

    // Create a linked directory (symlink on Unix; NTFS junction on Windows — no admin required).
    #[cfg(unix)]
    std::os::unix::fs::symlink(root.join("real_bin"), root.join("linked_bin")).unwrap();
    #[cfg(windows)]
    {
        let status = std::process::Command::new("cmd")
            .current_dir(root)
            .args(["/d", "/c", "mklink", "/J", "linked_bin", "real_bin"])
            .output()
            .unwrap();
        assert!(
            status.status.success(),
            "mklink /J failed: {}",
            String::from_utf8_lossy(&status.stderr)
        );
    }

    spec.executable =
        Path::new("linked_bin").join(format!("helper{}", std::env::consts::EXE_SUFFIX));
    let err = ExternalImporterBridge::new(root, &spec, ProjectTrust::Trusted)
        .err()
        .unwrap();
    assert!(
        matches!(err, ExternalToolError::Invalid(ref msg) if msg.contains("link")),
        "expected link rejection for directory link, got {err:?}"
    );

    // Also test link traversed through `..` (e.g. `linked_bin/../real_bin/helper.exe`).
    spec.executable = Path::new("linked_bin").join("..").join(&real_exe);
    let err = ExternalImporterBridge::new(root, &spec, ProjectTrust::Trusted)
        .err()
        .unwrap();
    assert!(
        matches!(err, ExternalToolError::Invalid(ref msg) if msg.contains("link")),
        "expected link rejection for parent-traversed link, got {err:?}"
    );

    // Also test absolute path traversing a directory link/junction.
    spec.executable = root
        .join("linked_bin")
        .join(format!("helper{}", std::env::consts::EXE_SUFFIX));
    let err = ExternalImporterBridge::new(root, &spec, ProjectTrust::Trusted)
        .err()
        .unwrap();
    assert!(
        matches!(err, ExternalToolError::Invalid(ref msg) if msg.contains("link")),
        "expected link rejection for absolute linked path, got {err:?}"
    );

    // On Unix (or Windows with Developer Mode), also verify final file symlink rejection.
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(root.join(&real_exe), root.join("link_exe")).unwrap();
        spec.executable = "link_exe".into();
        let err = ExternalImporterBridge::new(root, &spec, ProjectTrust::Trusted)
            .err()
            .unwrap();
        assert!(
            matches!(err, ExternalToolError::Invalid(ref msg) if msg.contains("link")),
            "expected link rejection for file symlink, got {err:?}"
        );
    }
    assert!(!root.join("calls").exists());
}

#[test]
fn builtin_kinds_namespaced_customs_and_corrupt_builtin_rejection_without_nic1_poisoning() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let spec = project(root);
    V1.install(root.join(&spec.executable));

    // 1. Corrupt built-in `image` (NIMG) is rejected BEFORE NIC1 publication!
    fs::create_dir_all(root.join("outputs")).unwrap();
    fs::write(root.join("outputs/bad.nimg"), b"corrupt-nimg-bytes").unwrap();
    write_response_file(
        &root.join("response"),
        &ExternalImporterResponse {
            protocol_version: EXTERNAL_IMPORTER_PROTOCOL_VERSION,
            status: ExternalToolStatus::Ok,
            products: vec![ExternalProducedProduct {
                path: "bad.nimg".into(),
                kind: "image".into(),
                name: None,
                product_dependencies: vec![],
                compression: ExternalProductCompression::Auto,
            }],
            dependencies: vec![],
            diagnostics: vec![],
            tool_fingerprint: "v1".into(),
        },
    );
    let err = cook_project(root, ProjectTrust::Trusted, || false, |_| {})
        .err()
        .unwrap();
    assert!(
        err.to_string().contains("invalid image payload"),
        "expected corrupt image error, got {err}"
    );
    assert!(
        !has_nic1_entries(root),
        "corrupt built-in product must never be published to NIC1"
    );

    // 2. Unknown single-segment kinds ("imge", "custom") are rejected cleanly.
    for bad_kind in ["imge", "custom"] {
        write_response_file(
            &root.join("response"),
            &ExternalImporterResponse {
                protocol_version: EXTERNAL_IMPORTER_PROTOCOL_VERSION,
                status: ExternalToolStatus::Ok,
                products: vec![ExternalProducedProduct {
                    path: "bad.nimg".into(),
                    kind: bad_kind.into(),
                    name: None,
                    product_dependencies: vec![],
                    compression: ExternalProductCompression::Auto,
                }],
                dependencies: vec![],
                diagnostics: vec![],
                tool_fingerprint: "v1".into(),
            },
        );
        let err = cook_project(root, ProjectTrust::Trusted, || false, |_| {})
            .err()
            .unwrap();
        assert!(
            err.to_string()
                .contains("invalid external importer product kind"),
            "expected InvalidProductKind for {bad_kind}, got {err}"
        );
    }
    assert!(
        !has_nic1_entries(root),
        "invalid kinds must never populate NIC1"
    );

    // 3. Valid cooked built-in `image` (NIMG) + built-in `raw` subproduct + namespaced custom kind succeed!
    let valid_nimg = ImageAsset::new(
        ImageExtent {
            width: 2,
            height: 2,
        },
        ImageFormat::Rgba8,
        ImageColorSpace::Srgb,
        vec![255; 16],
    )
    .unwrap()
    .encode_cooked()
    .unwrap();
    fs::remove_dir_all(root.join("outputs")).unwrap();
    fs::create_dir_all(root.join("outputs")).unwrap();
    fs::write(root.join("outputs/icon.nimg"), &valid_nimg).unwrap();
    fs::write(root.join("outputs/blob.raw"), b"raw-side").unwrap();
    fs::write(root.join("outputs/meta.custom"), b"namespaced-custom").unwrap();
    write_response_file(
        &root.join("response"),
        &ExternalImporterResponse {
            protocol_version: EXTERNAL_IMPORTER_PROTOCOL_VERSION,
            status: ExternalToolStatus::Ok,
            products: vec![
                ExternalProducedProduct {
                    path: "icon.nimg".into(),
                    kind: "image".into(),
                    name: None,
                    product_dependencies: vec![],
                    compression: ExternalProductCompression::Auto,
                },
                ExternalProducedProduct {
                    path: "blob.raw".into(),
                    kind: "raw".into(),
                    name: Some("blob".into()),
                    product_dependencies: vec![],
                    compression: ExternalProductCompression::Auto,
                },
                ExternalProducedProduct {
                    path: "meta.custom".into(),
                    kind: "studio.dialogue.v1".into(),
                    name: Some("custom".into()),
                    product_dependencies: vec![],
                    compression: ExternalProductCompression::Auto,
                },
            ],
            dependencies: vec![],
            diagnostics: vec![],
            tool_fingerprint: "v1".into(),
        },
    );
    let report = cook_project(root, ProjectTrust::Trusted, || false, |_| {}).unwrap();
    assert_eq!(report.assets, 3);
    assert!(has_nic1_entries(root));
    let archive = NpakArchive::open(&report.archive).unwrap();
    let id: AssetId = ID.parse().unwrap();
    assert_eq!(
        archive.read_kind(id, NpakEntryKind::Image).unwrap(),
        valid_nimg
    );
    assert_eq!(
        archive
            .read_product_kind(
                AssetProductRef::named(id, "blob").unwrap(),
                NpakEntryKind::Raw
            )
            .unwrap(),
        b"raw-side"
    );
    assert_eq!(
        archive
            .read_product_kind(
                AssetProductRef::named(id, "custom").unwrap(),
                NpakEntryKind::custom("studio.dialogue.v1").unwrap()
            )
            .unwrap(),
        b"namespaced-custom"
    );
}

#[test]
fn product_dependencies_cycles_missing_subproducts_and_compression_hints() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let mut spec = project(root);
    V1.install(root.join(&spec.executable));

    let id_a: AssetId = ID.parse().unwrap();
    let id_b: AssetId = ID_B.parse().unwrap();
    let id_c: AssetId = ID_C.parse().unwrap();
    let id_raw: AssetId = ID_RAW.parse().unwrap();

    let ref_a = AssetProductRef::primary(id_a);
    let ref_a_sub = AssetProductRef::named(id_a, "sub").unwrap();
    let ref_b = AssetProductRef::primary(id_b);
    let ref_c = AssetProductRef::primary(id_c);
    let ref_raw = AssetProductRef::primary(id_raw);

    // Add assets b.dialogue, c.dialogue, and leaf.bin (raw).
    fs::write(root.join("assets/b.dialogue"), b"B").unwrap();
    fs::write(
        root.join("assets/b.dialogue.meta"),
        format!(r#"AssetMeta(id:"{ID_B}",importer:"studio.dialogue",settings:())"#),
    )
    .unwrap();
    fs::write(root.join("assets/c.dialogue"), b"C").unwrap();
    fs::write(
        root.join("assets/c.dialogue.meta"),
        format!(r#"AssetMeta(id:"{ID_C}",importer:"studio.dialogue",settings:())"#),
    )
    .unwrap();
    fs::write(root.join("assets/leaf.bin"), b"leaf-data").unwrap();
    fs::write(
        root.join("assets/leaf.bin.meta"),
        format!(r#"AssetMeta(id:"{ID_RAW}",importer:"nara.raw",settings:())"#),
    )
    .unwrap();

    // 1. Happy path: multi-product + cross-asset product_dependencies + compression hints!
    // Use compressible 4 KiB payloads so None / Lz4 / Zstd / Auto are directly observable in NPAK.
    let compressible = vec![b'A'; 4096];
    let outputs = root.join("outputs.story.dialogue");
    fs::create_dir_all(&outputs).unwrap();
    for file in ["primary.bin", "sub.bin", "lz4.bin", "zstd.bin", "auto.bin"] {
        fs::write(outputs.join(file), &compressible).unwrap();
    }
    let ref_lz4 = AssetProductRef::named(id_a, "lz4").unwrap();
    let ref_zstd = AssetProductRef::named(id_a, "zstd").unwrap();
    let ref_auto = AssetProductRef::named(id_a, "auto").unwrap();
    write_response_file(
        &root.join("response.story.dialogue"),
        &ExternalImporterResponse {
            protocol_version: EXTERNAL_IMPORTER_PROTOCOL_VERSION,
            status: ExternalToolStatus::Ok,
            products: vec![
                ExternalProducedProduct {
                    path: "primary.bin".into(),
                    name: None,
                    kind: "studio.dialogue.v1".into(),
                    product_dependencies: vec![ref_a_sub],
                    compression: ExternalProductCompression::None,
                },
                ExternalProducedProduct {
                    path: "sub.bin".into(),
                    name: Some("sub".into()),
                    kind: "studio.dialogue.v1".into(),
                    product_dependencies: vec![ref_raw],
                    compression: ExternalProductCompression::None,
                },
                ExternalProducedProduct {
                    path: "lz4.bin".into(),
                    name: Some("lz4".into()),
                    kind: "raw".into(),
                    product_dependencies: vec![],
                    compression: ExternalProductCompression::Lz4,
                },
                ExternalProducedProduct {
                    path: "zstd.bin".into(),
                    name: Some("zstd".into()),
                    kind: "raw".into(),
                    product_dependencies: vec![],
                    compression: ExternalProductCompression::Zstd,
                },
                ExternalProducedProduct {
                    path: "auto.bin".into(),
                    name: Some("auto".into()),
                    kind: "raw".into(),
                    product_dependencies: vec![],
                    compression: ExternalProductCompression::Auto,
                },
            ],
            dependencies: vec![],
            diagnostics: vec![],
            tool_fingerprint: "v1".into(),
        },
    );
    let report = cook_project(root, ProjectTrust::Trusted, || false, |_| {}).unwrap();
    // 5 products from story.dialogue + 1 transitive leaf.bin pulled in via sub -> ref_raw!
    assert_eq!(report.assets, 6);
    let archive = NpakArchive::open(&report.archive).unwrap();
    assert_eq!(
        archive.entry_product(ref_a).unwrap().compression,
        NpakCompression::None
    );
    assert_eq!(
        archive.entry_product(ref_lz4).unwrap().compression,
        NpakCompression::Lz4
    );
    assert_eq!(
        archive.entry_product(ref_zstd).unwrap().compression,
        NpakCompression::Zstd
    );
    assert_eq!(
        archive.entry_product(ref_auto).unwrap().compression,
        NpakCompression::Lz4
    );
    assert_eq!(
        archive.read_kind(id_raw, NpakEntryKind::Raw).unwrap(),
        b"leaf-data"
    );
    drop(archive);

    // 2. Self-reference A -> A rejected.
    spec.version = "v-self".into();
    manifest(root, &spec);
    write_response_file(
        &root.join("response.story.dialogue"),
        &ExternalImporterResponse {
            protocol_version: EXTERNAL_IMPORTER_PROTOCOL_VERSION,
            status: ExternalToolStatus::Ok,
            products: vec![ExternalProducedProduct {
                path: "primary.bin".into(),
                name: None,
                kind: "studio.dialogue.v1".into(),
                product_dependencies: vec![ref_a],
                compression: ExternalProductCompression::Auto,
            }],
            dependencies: vec![],
            diagnostics: vec![],
            tool_fingerprint: "v-self".into(),
        },
    );
    let err = cook_project(root, ProjectTrust::Trusted, || false, |_| {})
        .err()
        .unwrap();
    assert!(
        err.to_string().contains("itself"),
        "expected self-reference rejection, got {err}"
    );

    // 3. Same-bundle cycle A -> A#sub -> A rejected.
    spec.version = "v-bundle-cycle".into();
    manifest(root, &spec);
    write_response_file(
        &root.join("response.story.dialogue"),
        &ExternalImporterResponse {
            protocol_version: EXTERNAL_IMPORTER_PROTOCOL_VERSION,
            status: ExternalToolStatus::Ok,
            products: vec![
                ExternalProducedProduct {
                    path: "primary.bin".into(),
                    name: None,
                    kind: "studio.dialogue.v1".into(),
                    product_dependencies: vec![ref_a_sub],
                    compression: ExternalProductCompression::Auto,
                },
                ExternalProducedProduct {
                    path: "sub.bin".into(),
                    name: Some("sub".into()),
                    kind: "studio.dialogue.v1".into(),
                    product_dependencies: vec![ref_a],
                    compression: ExternalProductCompression::Auto,
                },
            ],
            dependencies: vec![],
            diagnostics: vec![],
            tool_fingerprint: "v-bundle-cycle".into(),
        },
    );
    let err = cook_project(root, ProjectTrust::Trusted, || false, |_| {})
        .err()
        .unwrap();
    assert!(
        err.to_string().contains("product dependency cycle"),
        "expected same-bundle cycle rejection, got {err}"
    );

    // 4. Cross-source cycle A -> B -> C -> A rejected with full cycle chain!
    spec.version = "v-cross-cycle".into();
    manifest(root, &spec);
    for (name, target) in [
        ("story.dialogue", ref_b),
        ("b.dialogue", ref_c),
        ("c.dialogue", ref_a),
    ] {
        let out_dir = root.join(format!("outputs.{name}"));
        fs::create_dir_all(&out_dir).unwrap();
        fs::write(out_dir.join("out.bin"), name.as_bytes()).unwrap();
        write_response_file(
            &root.join(format!("response.{name}")),
            &ExternalImporterResponse {
                protocol_version: EXTERNAL_IMPORTER_PROTOCOL_VERSION,
                status: ExternalToolStatus::Ok,
                products: vec![ExternalProducedProduct {
                    path: "out.bin".into(),
                    name: None,
                    kind: "studio.dialogue.v1".into(),
                    product_dependencies: vec![target],
                    compression: ExternalProductCompression::Auto,
                }],
                dependencies: vec![],
                diagnostics: vec![],
                tool_fingerprint: "v-cross-cycle".into(),
            },
        );
    }
    let err = cook_project(root, ProjectTrust::Trusted, || false, |_| {})
        .err()
        .unwrap();
    let msg = err.to_string();
    assert!(
        msg.contains("product dependency cycle")
            && msg.contains(&ref_a.to_string())
            && msg.contains(&ref_b.to_string())
            && msg.contains(&ref_c.to_string()),
        "expected cross-source cycle A->B->C->A, got {msg}"
    );

    // 5. Missing named subproduct rejected with reference chain!
    spec.version = "v-missing-sub".into();
    manifest(root, &spec);
    let missing_sub = AssetProductRef::named(id_b, "does_not_exist").unwrap();
    write_response_file(
        &root.join("response.story.dialogue"),
        &ExternalImporterResponse {
            protocol_version: EXTERNAL_IMPORTER_PROTOCOL_VERSION,
            status: ExternalToolStatus::Ok,
            products: vec![ExternalProducedProduct {
                path: "out.bin".into(),
                name: None,
                kind: "studio.dialogue.v1".into(),
                product_dependencies: vec![missing_sub],
                compression: ExternalProductCompression::Auto,
            }],
            dependencies: vec![],
            diagnostics: vec![],
            tool_fingerprint: "v-missing-sub".into(),
        },
    );
    write_response_file(
        &root.join("response.b.dialogue"),
        &ExternalImporterResponse {
            protocol_version: EXTERNAL_IMPORTER_PROTOCOL_VERSION,
            status: ExternalToolStatus::Ok,
            products: vec![ExternalProducedProduct {
                path: "out.bin".into(),
                name: None,
                kind: "studio.dialogue.v1".into(),
                product_dependencies: vec![],
                compression: ExternalProductCompression::Auto,
            }],
            dependencies: vec![],
            diagnostics: vec![],
            tool_fingerprint: "v-missing-sub".into(),
        },
    );
    let err = cook_project(root, ProjectTrust::Trusted, || false, |_| {})
        .err()
        .unwrap();
    let msg = err.to_string();
    assert!(
        matches!(err.root_error(), DeliveryError::MissingProduct { reference, owner: Some(owner), .. } if *reference == missing_sub && *owner == ref_a),
        "expected MissingProduct for {missing_sub} owned by {ref_a}, got {err:?} ({msg})"
    );
}

#[test]
fn companion_escape_rejected_and_mid_run_mutation_prevents_nic1_caching() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let mut spec = project(root);
    V1.install(root.join(&spec.executable));

    fs::write(root.join("outside.txt"), b"secret").unwrap();
    fs::write(root.join("assets/words.bin"), b"initial").unwrap();
    fs::write(
        root.join("assets/words.bin.meta"),
        format!(r#"AssetMeta(id:"{ID_B}",importer:"nara.raw",settings:())"#),
    )
    .unwrap();

    // 1. Companion escaping asset root (`../outside.txt`, `../nara.toml`, absolute, backslash) is rejected!
    for escaped in [
        "../outside.txt",
        "../nara.toml",
        r"..\outside.txt",
        "/etc/passwd",
    ] {
        write_response_file(
            &root.join("response"),
            &ExternalImporterResponse {
                protocol_version: EXTERNAL_IMPORTER_PROTOCOL_VERSION,
                status: ExternalToolStatus::Ok,
                products: vec![ExternalProducedProduct {
                    path: "result.bin".into(),
                    name: None,
                    kind: "studio.dialogue.v1".into(),
                    product_dependencies: vec![],
                    compression: ExternalProductCompression::Auto,
                }],
                dependencies: vec![escaped.into()],
                diagnostics: vec![],
                tool_fingerprint: "v1".into(),
            },
        );
        assert!(
            cook_project(root, ProjectTrust::Trusted, || false, |_| {}).is_err(),
            "companion escape {escaped:?} must be rejected"
        );
    }
    assert!(
        !has_nic1_entries(root),
        "rejected companion escapes must not populate NIC1"
    );

    // 2. Concurrent companion mutation during tool execution prevents NIC1 publication (ADR-005)!
    write_response_file(
        &root.join("response"),
        &ExternalImporterResponse {
            protocol_version: EXTERNAL_IMPORTER_PROTOCOL_VERSION,
            status: ExternalToolStatus::Ok,
            products: vec![ExternalProducedProduct {
                path: "result.bin".into(),
                name: None,
                kind: "studio.dialogue.v1".into(),
                product_dependencies: vec![],
                compression: ExternalProductCompression::Auto,
            }],
            dependencies: vec!["words.bin".into()],
            diagnostics: vec![],
            tool_fingerprint: "v1".into(),
        },
    );
    spec.args[1] = "mutate_companion".into();
    manifest(root, &spec);
    let words = root.join("assets/words.bin");
    let original_mtime = fs::metadata(&words).unwrap().modified().unwrap();
    let racy = cook_project(root, ProjectTrust::Trusted, || false, |_| {}).unwrap();
    assert_eq!((racy.cache_hits, racy.cache_misses), (0, 1));
    assert!(
        !has_nic1_entries(root),
        "companion modified during tool execution must NOT be published to NIC1"
    );

    // Switching back to clean read-only execution misses (nothing cached from racy run), then hits!
    // Undo the fixture's future timestamp so the mutated bytes now predate the clean run.
    fs::File::options()
        .write(true)
        .open(words)
        .unwrap()
        .set_modified(original_mtime)
        .unwrap();
    spec.args[1] = "ok".into();
    manifest(root, &spec);
    let clean = cook_project(root, ProjectTrust::Trusted, || false, |_| {}).unwrap();
    assert_eq!((clean.cache_hits, clean.cache_misses), (0, 1));
    assert!(has_nic1_entries(root));
    let warm = cook_project(root, ProjectTrust::Trusted, || false, |_| {}).unwrap();
    assert_eq!((warm.cache_hits, warm.cache_misses), (1, 0));
}

#[test]
fn check_safe_fixes_inspect_asset_and_trusted_metadata_only_never_spawn_external_tools() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let mut spec = project(root);
    V1.install(root.join(&spec.executable));

    // Add a regular raw asset alongside the external-importer asset.
    fs::write(root.join("assets/readme.txt"), b"hello").unwrap();
    fs::write(
        root.join("assets/readme.txt.meta"),
        format!(r#"AssetMeta(id:"{ID_RAW}",importer:"nara.raw",settings:())"#),
    )
    .unwrap();

    // 1. `check_project`, `check_project_interruptible`, `apply_safe_fixes`, and `inspect_asset`
    //    must all succeed cleanly in metadata-only mode without spawning external tools.
    let _ = check_project(root).unwrap();
    let _ = check_project_interruptible(root, CheckOptions::default(), &mut || false).unwrap();
    let fix_report = apply_safe_fixes(root, true, &mut |_| Ok(()), &mut || false).unwrap();
    assert!(fix_report.dry_run);
    let raw_report = inspect_asset(root, "assets/readme.txt").unwrap();
    assert_eq!(raw_report.importer, "nara.raw");
    let ext_report = inspect_asset(root, "assets/story.dialogue").unwrap();
    assert_eq!(ext_report.importer, "studio.dialogue");
    assert!(
        !root.join("calls").exists(),
        "metadata-only check/fix/inspect must never execute external tools"
    );

    // 2. Even on a `Trusted` `AuthoringSession`, `InspectionMode::MetadataOnly` with a full
    //    Schema catalog must NEVER execute external tools!
    let catalog = inspection_catalog_with_cache(None).unwrap();
    let trusted_session = AuthoringSession::open_with_trust(root, ProjectTrust::Trusted).unwrap();
    let trusted_index = trusted_session.inspect().unwrap();
    let report = trusted_index
        .inspect_dependencies(
            trusted_session.manifest().delivery.as_ref(),
            &[],
            Some(&catalog),
            InspectionMode::MetadataOnly,
            &mut || false,
        )
        .unwrap();
    assert!(
        report.diagnostics.is_empty(),
        "trusted MetadataOnly inspection failed: {:?}",
        report.diagnostics
    );
    assert!(
        !root.join("calls").exists(),
        "Trusted InspectionMode::MetadataOnly must NEVER spawn external tools"
    );

    // 3. In `InspectionMode::Validate`, `tools` cancellation is threaded through `Inspection`.
    spec.args[1] = "hang".into();
    manifest(root, &spec);
    let hang_session = AuthoringSession::open_with_trust(root, ProjectTrust::Trusted).unwrap();
    let hang_index = hang_session.inspect().unwrap();
    let err = hang_index
        .inspect_dependencies(
            hang_session.manifest().delivery.as_ref(),
            &[],
            Some(&catalog),
            InspectionMode::Validate,
            &mut || fs::read_to_string(root.join("calls")).is_ok_and(|s| !s.is_empty()),
        )
        .err()
        .unwrap();
    assert_eq!(err, Cancelled);
    assert_eq!(calls(root), 1);
}

#[test]
fn cook_receipt_freshness_detects_external_tool_binary_and_manifest_config_changes() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let mut spec = project(root);
    V1.install(root.join(&spec.executable));
    let assets_dir = root.join("assets");

    let first = cook_project(root, ProjectTrust::Trusted, || false, |_| {}).unwrap();
    assert_eq!(
        (first.cache_hits, first.cache_misses, calls(root)),
        (0, 1, 1)
    );

    // Unchanged project verifies fresh in both `verify_bake_archive` and `verify_delivery_archive_interruptible`
    // without spawning the external tool.
    verify_bake_archive(root, &assets_dir).unwrap();
    assert!(
        verify_delivery_archive_interruptible(root, &assets_dir, || false)
            .unwrap()
            .is_some()
    );
    assert_eq!(
        calls(root),
        1,
        "freshness checks must not spawn external tools"
    );

    // 1. Replacing the tool binary invalidates both receipt verifiers with RecookRequired.
    V2.install(root.join(&spec.executable));
    assert!(matches!(
        verify_bake_archive(root, &assets_dir),
        Err(DeliveryError::RecookRequired(_))
    ));
    assert!(matches!(
        verify_delivery_archive_interruptible(root, &assets_dir, || false),
        Err(DeliveryError::RecookRequired(_))
    ));
    assert_eq!(calls(root), 1);

    // Re-cooking refreshes the receipt for v2.
    cook_project(root, ProjectTrust::Trusted, || false, |_| {}).unwrap();
    assert_eq!(calls(root), 2);
    verify_bake_archive(root, &assets_dir).unwrap();
    assert!(
        verify_delivery_archive_interruptible(root, &assets_dir, || false)
            .unwrap()
            .is_some()
    );

    // 2. Changing `[plugins.external_importers]` manifest config (e.g. args/version) invalidates both.
    spec.args.push("--extra".into());
    manifest(root, &spec);
    assert!(matches!(
        verify_bake_archive(root, &assets_dir),
        Err(DeliveryError::RecookRequired(_))
    ));
    assert!(matches!(
        verify_delivery_archive_interruptible(root, &assets_dir, || false),
        Err(DeliveryError::RecookRequired(_))
    ));
    assert_eq!(calls(root), 2);
}

#[test]
fn companion_zero_sleep_same_size_and_meta_mutations_prevent_nic1_caching() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let mut spec = project(root);
    V1.install(root.join(&spec.executable));

    fs::write(root.join("assets/words.bin"), b"initial").unwrap();
    fs::write(
        root.join("assets/words.bin.meta"),
        format!(r#"AssetMeta(id:"{ID_B}",importer:"nara.raw",settings:())"#),
    )
    .unwrap();
    write_response_file(
        &root.join("response"),
        &ExternalImporterResponse {
            protocol_version: EXTERNAL_IMPORTER_PROTOCOL_VERSION,
            status: ExternalToolStatus::Ok,
            products: vec![ExternalProducedProduct {
                path: "result.bin".into(),
                name: None,
                kind: "studio.dialogue.v1".into(),
                product_dependencies: vec![],
                compression: ExternalProductCompression::Auto,
            }],
            dependencies: vec!["words.bin".into()],
            diagnostics: vec![],
            tool_fingerprint: "v1".into(),
        },
    );

    // 1. Zero-sleep, same-length content mutation caught deterministically by pre-spawn snapshot.
    spec.args[1] = "mutate_companion_fast".into();
    manifest(root, &spec);
    let fast_racy = cook_project(root, ProjectTrust::Trusted, || false, |_| {}).unwrap();
    assert_eq!((fast_racy.cache_hits, fast_racy.cache_misses), (0, 1));
    assert!(
        !has_nic1_entries(root),
        "zero-sleep same-length companion mutation must NOT be published to NIC1"
    );

    // 2. Zero-sleep companion `.meta` byte mutation (same UUID) also prevented from NIC1.
    spec.args[1] = "mutate_companion_meta".into();
    manifest(root, &spec);
    let meta_racy = cook_project(root, ProjectTrust::Trusted, || false, |_| {}).unwrap();
    assert_eq!((meta_racy.cache_hits, meta_racy.cache_misses), (0, 1));
    assert!(
        !has_nic1_entries(root),
        "companion .meta mutation during tool execution must NOT be published to NIC1"
    );
}

#[test]
fn embedded_self_loop_and_intra_bundle_cycle_from_external_tool_are_rejected_before_nic1() {
    use nara_asset::{
        model::{ModelAsset, ModelNode, ModelPrimitive},
        tilemap::{TileAtlasLayout, TileDefinition, TileSetAsset, TileSetMaps},
    };
    use nara_core::{Affine3A, Vec2};

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let mut spec = project(root);
    V1.install(root.join(&spec.executable));

    let id: AssetId = ID.parse().unwrap();
    let sub = AssetProductRef::named(id, "sub").unwrap();

    // 1. Embedded self-loop: TileSet referencing its own primary UUID as `image`.
    let self_tileset = TileSetAsset {
        auto_layers: vec![],
        animations: Vec::new(),
        image: id,
        maps: TileSetMaps::default(),
        layout: TileAtlasLayout::new(Vec2::new(4.0, 4.0), 1, 1).unwrap(),
        sampler: nara_asset::image::SamplerDescriptor::NEAREST_CLAMP,
        tiles: vec![TileDefinition::default()],
        terrains: Vec::new(),
        rules: Vec::new(),
    }
    .encode_cooked()
    .unwrap();
    fs::create_dir_all(root.join("outputs")).unwrap();
    fs::write(root.join("outputs/self.ntls"), &self_tileset).unwrap();
    write_response_file(
        &root.join("response"),
        &ExternalImporterResponse {
            protocol_version: EXTERNAL_IMPORTER_PROTOCOL_VERSION,
            status: ExternalToolStatus::Ok,
            products: vec![ExternalProducedProduct {
                path: "self.ntls".into(),
                name: None,
                kind: "tile_set".into(),
                product_dependencies: vec![],
                compression: ExternalProductCompression::Auto,
            }],
            dependencies: vec![],
            diagnostics: vec![],
            tool_fingerprint: "v1".into(),
        },
    );
    let err = cook_project(root, ProjectTrust::Trusted, || false, |_| {})
        .err()
        .unwrap();
    assert!(
        err.to_string().contains("itself"),
        "expected embedded self-loop rejection, got {err}"
    );
    assert!(
        !has_nic1_entries(root),
        "embedded self-loop must never be written to NIC1"
    );

    // 2. Intra-bundle cycle via embedded Model -> A#sub and explicit A#sub -> A.
    let model_bytes = ModelAsset::new(vec![ModelNode {
        id: "0193a100-1111-7000-8000-000000000099".parse().unwrap(),
        name: "root".into(),
        parent: None,
        local_transform: Affine3A::IDENTITY,
        primitives: vec![ModelPrimitive {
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
    fs::write(root.join("outputs/model.nmdl"), &model_bytes).unwrap();
    fs::write(root.join("outputs/sub.raw"), b"sub").unwrap();
    spec.version = "v-embed-cycle".into();
    manifest(root, &spec);
    write_response_file(
        &root.join("response"),
        &ExternalImporterResponse {
            protocol_version: EXTERNAL_IMPORTER_PROTOCOL_VERSION,
            status: ExternalToolStatus::Ok,
            products: vec![
                ExternalProducedProduct {
                    path: "model.nmdl".into(),
                    name: None,
                    kind: "model".into(),
                    product_dependencies: vec![],
                    compression: ExternalProductCompression::Auto,
                },
                ExternalProducedProduct {
                    path: "sub.raw".into(),
                    name: Some("sub".into()),
                    kind: "raw".into(),
                    product_dependencies: vec![AssetProductRef::primary(id)],
                    compression: ExternalProductCompression::Auto,
                },
            ],
            dependencies: vec![],
            diagnostics: vec![],
            tool_fingerprint: "v-embed-cycle".into(),
        },
    );
    let err = cook_project(root, ProjectTrust::Trusted, || false, |_| {})
        .err()
        .unwrap();
    assert!(
        err.to_string().contains("product dependency cycle"),
        "expected embedded intra-bundle cycle rejection, got {err}"
    );
    assert!(
        !has_nic1_entries(root),
        "embedded intra-bundle cycle must never be written to NIC1"
    );
}

#[test]
fn real_tool_cooks_caches_invalidates_and_cancels() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let mut spec = project(root);
    V1.install(root.join(&spec.executable));
    fs::write(root.join("assets/words.bin"), b"alpha").unwrap();
    fs::write(
        root.join("assets/words.bin.meta"),
        r#"AssetMeta(id:"0193a100-1111-7000-8000-000000000002",importer:"nara.raw",settings:())"#,
    )
    .unwrap();
    let mut reply =
        ExternalImporterResponse::read_json(fs::File::open(root.join("response")).unwrap(), 8192)
            .unwrap();
    reply.dependencies.push("words.bin".into());
    fs::write(root.join("response"), reply.to_json().unwrap()).unwrap();
    let cook = |trust| cook_project(root, trust, || false, |_| {});
    assert!(cook(ProjectTrust::Untrusted).is_err());
    assert!(!root.join("calls").exists());
    let session = AuthoringSession::open_with_trust(root, ProjectTrust::Trusted).unwrap();
    assert_eq!(
        external_importers(session.manifest()).unwrap(),
        [spec.clone()]
    );
    assert_eq!(
        session.manifest().plugins["unrelated"]["keep"].as_integer(),
        Some(42)
    );
    assert_eq!(
        session
            .importers()
            .importer_for_path(&AssetSourcePath::new("assets/STORY.DIALOGUE").unwrap()),
        Some("studio.dialogue")
    );
    let first = cook(ProjectTrust::Trusted).unwrap();
    assert_eq!(
        (first.cache_hits, first.cache_misses, calls(root)),
        (0, 1, 1)
    );
    assert!(first.diagnostics.iter().any(|d| d.code == "studio.line"));
    let request =
        ExternalImporterRequest::read_json(fs::File::open(root.join("request")).unwrap(), 8192)
            .unwrap();
    assert_eq!(request.tool_id, spec.tool_id);
    assert_eq!(request.asset_id, ID);
    assert!(request.meta_ron.unwrap().contains("studio.dialogue"));
    assert!(!request.output_dir.exists());
    let archive = NpakArchive::open(&first.archive).unwrap();
    assert_eq!(
        archive
            .read_kind(
                ID.parse().unwrap(),
                NpakEntryKind::custom("studio.dialogue.v1").unwrap()
            )
            .unwrap(),
        b"Welcome!"
    );
    drop(archive);
    assert!(has_nic1_entries(root));
    let warm = cook(ProjectTrust::Trusted).unwrap();
    assert_eq!((warm.cache_hits, warm.cache_misses, calls(root)), (1, 0, 1));
    spec.version = "v2".into();
    manifest(root, &spec);
    reply.tool_fingerprint = "v2".into();
    fs::write(root.join("response"), reply.to_json().unwrap()).unwrap();
    assert_eq!(cook(ProjectTrust::Trusted).unwrap().cache_misses, 1);
    assert_eq!(calls(root), 2);
    let digest = blake3::hash(&fs::read(root.join(&spec.executable)).unwrap())
        .to_hex()
        .to_string();
    spec.content_digest = Some(digest.clone());
    manifest(root, &spec);
    reply.tool_fingerprint = digest;
    fs::write(root.join("response"), reply.to_json().unwrap()).unwrap();
    assert_eq!(cook(ProjectTrust::Trusted).unwrap().cache_misses, 1);
    assert_eq!(calls(root), 3);
    fs::write(root.join("assets/words.bin"), b"bravo").unwrap();
    assert_eq!(cook(ProjectTrust::Trusted).unwrap().cache_misses, 1);
    assert_eq!(calls(root), 4);
    assert_eq!(cook(ProjectTrust::Trusted).unwrap().cache_hits, 1);
    assert_eq!(calls(root), 4);
    spec.args[1] = "hang".into();
    manifest(root, &spec);
    let result = cook_project(
        root,
        ProjectTrust::Trusted,
        || fs::read_to_string(root.join("calls")).is_ok_and(|s| s.lines().count() == 5),
        |_| {},
    );
    assert!(
        matches!(result, Err(DeliveryError::Interrupted)),
        "{result:?}"
    );
    assert_eq!(calls(root), 5);
}

#[test]
fn real_tool_rejects_invalid_or_stale_build_identity_before_collecting_products() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let mut spec = project(root);
    V1.install(root.join(&spec.executable));
    let actual_digest = blake3::hash(&fs::read(root.join(&spec.executable)).unwrap())
        .to_hex()
        .to_string();
    let other_digest = blake3::hash(b"other-build").to_hex().to_string();
    let meta = AssetMeta::from_ron(format!(
        r#"AssetMeta(id:"{ID}",importer:"studio.dialogue",settings:())"#,
    ))
    .unwrap();
    let context = ImportContext::new(&meta, "host");
    for (i, (digest, reported)) in [
        (None, ""),
        (None, "v1\n"),
        (None, "V1"),
        (Some(actual_digest.as_str()), "v1"),
        (Some(actual_digest.as_str()), other_digest.as_str()),
    ]
    .into_iter()
    .enumerate()
    {
        spec.content_digest = digest.map(str::to_owned);
        response(root, "missing.bin", reported);
        let tool = ExternalImporterBridge::new(root, &spec, ProjectTrust::Trusted).unwrap();
        let result = tool.import_checked(b"input", &context);
        assert!(
            matches!(result, Err(ExternalToolError::Invalid(ref reason)) if reason.contains("tool_fingerprint")),
            "{result:?}"
        );
        assert!(tool.diagnostics().is_empty());
        assert_eq!(calls(root), i + 1);
    }
}

#[test]
fn real_tool_bounds_pipes_reaps_and_confines_products() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let mut spec = project(root);
    V1.install(root.join(&spec.executable));
    let meta = AssetMeta::from_ron(format!(
        r#"AssetMeta(id:"{ID}",importer:"studio.dialogue",settings:"{}")"#,
        "x".repeat(55_000)
    ))
    .unwrap();
    let context = ImportContext::new(&meta, "host");
    for (i, (mode, path)) in [
        ("stdout", "result.bin"),
        ("stderr", "result.bin"),
        ("hang", "result.bin"),
        ("exit", "result.bin"),
        ("escape", "../escape.bin"),
        ("hardlink", "link.bin"),
        #[cfg(unix)]
        ("symlink", "link/source"),
        ("duplex", "result.bin"),
    ]
    .into_iter()
    .enumerate()
    {
        spec.args[1] = mode.into();
        spec.timeout_ms = if mode == "hang" { 1000 } else { 10_000 };
        if mode == "duplex" {
            spec.max_stderr_bytes = 256 * 1024;
        }
        response(root, path, "v1");
        let tool = ExternalImporterBridge::new(root, &spec, ProjectTrust::Trusted).unwrap();
        let result = tool.import_checked(b"input", &context);
        match mode {
            "hang" => assert!(
                matches!(
                    result,
                    Err(ExternalToolError::Process(ToolWaitError::TimedOut))
                ),
                "{result:?}"
            ),
            "exit" => assert!(
                matches!(result,Err(ExternalToolError::Exit {ref stderr,..}) if stderr.contains("deliberate failure")),
                "{result:?}"
            ),
            "stdout" | "stderr" => assert!(
                matches!(result,Err(ExternalToolError::Process(ToolWaitError::Io(ref e))) if e.kind()==std::io::ErrorKind::FileTooLarge),
                "{result:?}"
            ),
            "duplex" => assert_eq!(result.unwrap().primary().bytes, b"input"),
            _ => assert!(result.is_err(), "{mode} escaped confinement"),
        }
        assert_eq!(calls(root), i + 1);
    }
}
