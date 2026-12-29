#![cfg(all(
    feature = "delivery",
    any(target_os = "linux", target_os = "macos", windows)
))]

use nara_asset::{
    AssetMeta, AssetProductRef, GAMEPLAY_IMPORTER, ImportedBundle, ImporterRegistry, NpakEntryKind,
    RAW_IMPORTER, cook::hash,
};
use nara_cook::{delivery::*, process::ProjectTrust};
use std::{fs, path::Path};

const ID: &str = "0193a100-1111-7000-8000-000000000001";
const SOURCE: &str = r#"(catalog_id:"relay",rules_version:1,tags:[],attributes:[],effects:[],abilities:[],interactables:[])"#;
const NAME: &str = "relay.gameplay.ron";

fn meta(importer: &str) -> AssetMeta {
    AssetMeta::from_ron(format!(
        r#"AssetMeta(id:"{ID}",importer:"{importer}",settings:())"#
    ))
    .unwrap()
}
fn project(name: &str, importer: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let assets = root.join("assets");
    fs::create_dir(&assets).unwrap();
    fs::write(
        root.join("nara.toml"),
        format!("[project]\nname='Game'\nversion='1.0.0'\n[delivery]\nassets=['{ID}']\n"),
    )
    .unwrap();
    fs::write(assets.join(name), SOURCE).unwrap();
    fs::write(assets.join(format!("{name}.meta")), meta(importer).as_ron()).unwrap();
    dir
}
fn cook(root: &Path) -> Result<DeliveryReport, DeliveryError> {
    cook_project(root, ProjectTrust::Untrusted, || false, |_| {})
}
fn recook_reason(root: &Path) -> String {
    match verify_bake_archive(root, &root.join("assets")) {
        Err(DeliveryError::RecookRequired(err)) => err.to_string(),
        _ => panic!("expected RecookRequired"),
    }
}

fn custom_cook(root: &Path, kind: NpakEntryKind) -> Result<DeliveryReport, DeliveryError> {
    let mut registry = ImporterRegistry::new();
    registry
        .register_path_independent_adapter("studio.rules", "v1", move |bytes, ctx| {
            Ok(ImportedBundle::primary_only(
                ctx.source_id(),
                kind,
                bytes.to_vec(),
                vec![],
            ))
        })
        .unwrap();
    cook_project_with_importers(root, ProjectTrust::Untrusted, registry, || false, |_| {})
}

#[test]
fn uncached_cook_admits_every_product_before_pack_validation() {
    use nara_asset::ImportedProduct;
    for kind in [NpakEntryKind::AiBundle, NpakEntryKind::Gameplay] {
        for named in [false, true] {
            let dir = project("relay.bin", "studio.rules");
            let mut registry = ImporterRegistry::new();
            let limit = kind.default_max_product_bytes().unwrap();
            registry
                .register_path_independent_adapter("studio.rules", "v1", move |_, ctx| {
                    let id = ctx.source_id();
                    let bytes = vec![0; limit + 1];
                    if named {
                        ImportedBundle::new(
                            ImportedProduct::new(
                                AssetProductRef::primary(id),
                                NpakEntryKind::Raw,
                                vec![],
                                vec![],
                            ),
                            vec![ImportedProduct::new(
                                AssetProductRef::named(id, "extra").unwrap(),
                                kind,
                                bytes,
                                vec![],
                            )],
                        )
                    } else {
                        Ok(ImportedBundle::primary_only(id, kind, bytes, vec![]))
                    }
                })
                .unwrap();
            let error = cook_project_with_options(
                dir.path(),
                ProjectTrust::Untrusted,
                CookOptions::default().with_bypass_cache(true),
                registry,
                || false,
                |_| {},
            )
            .unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains(&format!("{kind:?} product exceeds {limit} bytes")),
                "{error}"
            );
        }
    }
}

fn check_old_raw_receipt(root: &Path, report: DeliveryReport) {
    verify_bake_archive(root, &root.join("assets")).unwrap();
    for suffix in ["", ".meta"] {
        fs::rename(
            root.join(format!("assets/relay.bin{suffix}")),
            root.join(format!("assets/{NAME}{suffix}")),
        )
        .unwrap();
    }
    let receipt = report.archive.with_file_name("game.npak.receipt.json");
    let old = fs::read_to_string(&receipt).unwrap();
    fs::write(receipt, old.replace("relay.bin", NAME)).unwrap();
    let reason = recook_reason(root);
    assert!(reason.contains("requires a cooked importer"), "{reason}");
    let archive = open_bake_archive(root, &root.join("assets"), || false).unwrap();
    let index = nara_cook::source::Inspection::open(root).unwrap();
    let mut bake = nara_cook::baked_scene::BakeDependencies::default();
    let error = archive
        .record_dependencies(&index, ID.parse().unwrap(), &mut bake)
        .unwrap_err();
    assert!(
        matches!(error, DeliveryError::RecookRequired(ref err) if err.to_string() == reason),
        "{error}"
    );
}

#[test]
fn raw_override_and_pre_upgrade_raw_receipts_are_rejected() {
    for importer in [RAW_IMPORTER, "studio.rules"] {
        let dir = project("relay.bin", importer);
        let root = dir.path();
        let run = || {
            if importer == RAW_IMPORTER {
                cook(root)
            } else {
                custom_cook(root, NpakEntryKind::Raw)
            }
        };
        check_old_raw_receipt(root, run().unwrap());
        let error = run().unwrap_err();
        assert!(
            error.to_string().contains("require a cooked importer"),
            "{error}"
        );
    }
}

#[test]
fn reserved_suffix_accepts_a_typed_project_importer() {
    let dir = project(NAME, "studio.rules");
    let root = dir.path();
    let kind = NpakEntryKind::custom("studio.rules").unwrap();
    custom_cook(root, kind).unwrap();
    let archive = verify_bake_archive(root, &root.join("assets")).unwrap();
    assert_eq!(archive.entry(ID.parse().unwrap()).unwrap().kind, kind);
}

#[cfg(not(feature = "ai"))]
#[test]
fn host_ai_primary_and_named_products_fail_before_receipt_origin_dispatch() {
    use nara_asset::cooked::{NpakCompression, NpakInput, encode_npak};
    for named in [false, true] {
        let dir = project("relay.bin", "studio.rules");
        let root = dir.path();
        let report = custom_cook(root, NpakEntryKind::Raw).unwrap();
        let id = ID.parse().unwrap();
        let mut rows = vec![NpakInput::new(
            id,
            if named {
                NpakEntryKind::Raw
            } else {
                NpakEntryKind::AiBundle
            },
            b"fixture",
            NpakCompression::None,
        )];
        if named {
            rows.push(NpakInput::for_product(
                AssetProductRef::named(id, "brain").unwrap(),
                NpakEntryKind::AiBundle,
                b"fixture",
                NpakCompression::None,
            ));
        }
        let bytes = encode_npak(&rows).unwrap();
        fs::write(&report.archive, &bytes).unwrap();
        let path = report.archive.with_file_name("game.npak.receipt.json");
        let mut receipt: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(receipt["cook"]["inputs"]["imports"][ID]["origin"], "Host");
        receipt["archive"]["len"] = bytes.len().into();
        receipt["archive"]["hash"] = hash::hash_bytes(&bytes).to_hex().to_string().into();
        fs::write(path, serde_json::to_vec(&receipt).unwrap()).unwrap();
        assert!(recook_reason(root).contains("ai Cook feature"));
        assert!(matches!(
            open_bake_archive(root, &root.join("assets"), || false),
            Err(DeliveryError::RecookRequired(_))
        ));
        assert!(matches!(
            verify_delivery_archive_interruptible(root, &root.join("assets"), || false),
            Err(DeliveryError::RecookRequired(_))
        ));
    }
}

#[cfg(not(feature = "gameplay"))]
mod disabled {
    use super::*;
    use nara_asset::{
        ImportError,
        cooked::{NpakCompression, NpakInput, encode_npak},
    };

    #[test]
    fn gameplay_importer_is_unavailable_even_for_old_evidence() {
        assert!(
            default_importers()
                .unwrap()
                .get(GAMEPLAY_IMPORTER)
                .is_none()
        );
        let dir = project(NAME, GAMEPLAY_IMPORTER);
        let error = cook(dir.path()).unwrap_err();
        let cause = match &error {
            DeliveryError::Dependency { source, .. } => source.as_ref(),
            _ => &error,
        };
        assert!(
            matches!(cause, DeliveryError::AssetImport { source, .. } if matches!(source.as_ref(), ImportError::UnknownImporter(_))),
            "{error}"
        );

        let old = project("relay.bin", RAW_IMPORTER);
        let root = old.path();
        let report = cook(root).unwrap();
        let sidecar = meta(GAMEPLAY_IMPORTER);
        fs::write(root.join("assets/relay.bin.meta"), sidecar.as_ron()).unwrap();
        let receipt = report.archive.with_file_name("game.npak.receipt.json");
        let mut data: serde_json::Value =
            serde_json::from_slice(&fs::read(&receipt).unwrap()).unwrap();
        data["cook"]["inputs"]["files"]["assets/relay.bin"]["sidecar_hash"] =
            hash::hash_bytes(sidecar.as_ron().as_bytes())
                .to_hex()
                .to_string()
                .into();
        fs::write(receipt, serde_json::to_vec(&data).unwrap()).unwrap();
        let reason = recook_reason(root);
        assert!(
            reason.contains("'nara.gameplay' is unavailable"),
            "{reason}"
        );
    }

    #[test]
    fn archive_gate_checks_named_products_even_with_a_valid_raw_receipt() {
        let dir = project("relay.bin", RAW_IMPORTER);
        let root = dir.path();
        let report = cook(root).unwrap();
        let id = ID.parse().unwrap();
        let archive = encode_npak(&[
            NpakInput::new(
                id,
                NpakEntryKind::Raw,
                SOURCE.as_bytes(),
                NpakCompression::None,
            ),
            NpakInput::for_product(
                AssetProductRef::named(id, "catalog").unwrap(),
                NpakEntryKind::Gameplay,
                b"NGLY",
                NpakCompression::None,
            ),
        ])
        .unwrap();
        fs::write(&report.archive, &archive).unwrap();
        let receipt = report.archive.with_file_name("game.npak.receipt.json");
        let mut data: serde_json::Value =
            serde_json::from_slice(&fs::read(&receipt).unwrap()).unwrap();
        data["archive"]["len"] = archive.len().into();
        data["archive"]["hash"] = hash::hash_bytes(&archive).to_hex().to_string().into();
        fs::write(receipt, serde_json::to_vec(&data).unwrap()).unwrap();
        let reason = recook_reason(root);
        assert!(reason.contains("gameplay Cook feature"), "{reason}");
    }
}

#[cfg(feature = "gameplay")]
mod enabled {
    use super::*;
    use nara_asset::ImportContext;
    use nara_cook::external_importer::{ExternalImporterBridge, ExternalToolError};
    use nara_dev_protocol::external_tool::*;
    use nara_gameplay::{compile_ron, decode_cooked};

    #[test]
    fn same_id_adapter_cannot_raise_gameplay_source_limit() {
        let dir = project(NAME, GAMEPLAY_IMPORTER);
        let limit = nara_gameplay::MAX_GAMEPLAY_SOURCE_BYTES;
        fs::write(dir.path().join("assets").join(NAME), vec![b' '; limit + 1]).unwrap();
        let mut registry = ImporterRegistry::new();
        registry
            .register_path_independent_adapter(GAMEPLAY_IMPORTER, "studio.v1", |_, _| {
                panic!("oversized source reached the adapter")
            })
            .unwrap();
        let error = cook_project_with_importers(
            dir.path(),
            ProjectTrust::Untrusted,
            registry,
            || false,
            |_| {},
        )
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains(&format!("source exceeds {limit} bytes")),
            "{error}"
        );
    }

    #[test]
    fn cook_applies_gameplay_budget_to_existing_nic1_entries() {
        let dir = project(NAME, GAMEPLAY_IMPORTER);
        let limit = nara_gameplay::GameplayLimits::MAX.max_cooked_bytes;
        // Get the current contextual key from a valid Cook, then frame an old NIC1 entry
        // independently of today's writer and its mandatory admission policy.
        cook(dir.path()).unwrap();
        let cache = nara_core::ProjectWorkspaceLayout::new(dir.path()).import_cache_dir();
        let (path, key) = fs::read_dir(cache)
            .unwrap()
            .find_map(|entry| {
                let path = entry.unwrap().path();
                let key = path.file_stem()?.to_str()?.strip_prefix("bundle-")?;
                let key = blake3::Hash::from_hex(key).unwrap();
                Some((path, key))
            })
            .unwrap();
        let mut entry = b"NIC1".to_vec();
        entry.extend_from_slice(&[0; 32]); // Checksum placeholder.
        entry.extend_from_slice(&[0; 8]); // Empty file and stem tables.
        entry.extend_from_slice(&1u32.to_le_bytes());
        entry.extend_from_slice(&AssetProductRef::primary(ID.parse().unwrap()).to_bytes());
        entry.extend_from_slice(&NpakEntryKind::Gameplay.to_wire().to_le_bytes());
        entry.extend_from_slice(&0u32.to_le_bytes()); // No dependencies.
        entry.extend_from_slice(&((limit + 1) as u32).to_le_bytes());
        entry.resize(entry.len() + limit + 1, 0);
        let checksum = blake3::Hasher::new()
            .update(b"nara.import-cache.bundle.v1\0")
            .update(key.as_bytes())
            .update(&entry[36..])
            .finalize();
        entry[4..36].copy_from_slice(checksum.as_bytes());
        fs::write(path, entry).unwrap();
        let error = cook(dir.path()).unwrap_err();
        assert!(
            error
                .to_string()
                .contains(&format!("Gameplay product exceeds {limit} bytes")),
            "{error}"
        );
    }

    #[test]
    fn cold_and_warm_nic1_publish_identical_receipted_archives() {
        let dir = project(NAME, GAMEPLAY_IMPORTER);
        let root = dir.path();
        let cold = cook(root).unwrap();
        assert_eq!((cold.cache_hits, cold.cache_misses), (0, 1));
        let first = fs::read(&cold.archive).unwrap();
        let warm = cook(root).unwrap();
        assert_eq!((warm.cache_hits, warm.cache_misses), (1, 0));
        assert_eq!(first, fs::read(&warm.archive).unwrap());
        let npak = verify_bake_archive(root, &root.join("assets")).unwrap();
        let bytes = npak
            .read_kind(ID.parse().unwrap(), NpakEntryKind::Gameplay)
            .unwrap();
        assert_eq!(bytes, compile_ron(SOURCE).unwrap());
        assert_eq!(
            decode_cooked(&bytes).unwrap().digest().0,
            *hash::hash_bytes(&bytes).as_bytes()
        );
    }

    #[test]
    fn corrupt_products_with_valid_nic1_envelopes_fail_on_warm_hits() {
        let other =
            AssetProductRef::primary("0193a100-1111-7000-8000-000000000002".parse().unwrap());
        for (kind, bytes, deps, reason) in [
            (NpakEntryKind::Gameplay, b"bad!".to_vec(), vec![], "magic"),
            (
                NpakEntryKind::Gameplay,
                compile_ron(SOURCE).unwrap(),
                vec![other],
                "forbids product dependencies",
            ),
            (
                NpakEntryKind::Raw,
                b"raw".to_vec(),
                vec![],
                "must emit Gameplay",
            ),
        ] {
            // A faulty adapter with the stock version writes a checksummed NIC1 entry.
            // The second Cook uses only stock importers, which would succeed on a miss.
            let dir = project(NAME, GAMEPLAY_IMPORTER);
            let mut registry = ImporterRegistry::new();
            registry
                .register_path_independent_adapter(
                    GAMEPLAY_IMPORTER,
                    "nara.gameplay.ngly.v1",
                    move |_, ctx| {
                        Ok(ImportedBundle::primary_only(
                            ctx.source_id(),
                            kind,
                            bytes.clone(),
                            deps.clone(),
                        ))
                    },
                )
                .unwrap();
            let cold = cook_project_with_importers(
                dir.path(),
                ProjectTrust::Untrusted,
                registry,
                || false,
                |_| {},
            )
            .unwrap_err();
            assert!(cold.to_string().contains(reason), "{cold}");
            let warm = cook(dir.path()).unwrap_err();
            assert!(warm.to_string().contains(reason), "{warm}");
        }
    }

    #[test]
    fn external_bridge_validates_primary_and_named_products_before_caching() {
        use std::{
            io::Write,
            process::{Command, Stdio},
        };
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let spec = ExternalToolSpec {
            tool_id: "studio.rules".into(),
            executable: format!("helper{}", std::env::consts::EXE_SUFFIX).into(),
            args: vec![root.display().to_string()],
            extensions: vec!["rules".into()],
            version: "v1".into(),
            content_digest: None,
            timeout_ms: 10000,
            max_stdout_bytes: 8192,
            max_stderr_bytes: 8192,
        };
        let mut rustc = Command::new("rustc")
            .current_dir(root)
            .args(["--edition=2024", "--crate-name=helper", "-", "-o"])
            .arg(&spec.executable)
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        rustc
            .stdin
            .take()
            .unwrap()
            .write_all(
                br#"
            use std::{fs, io::Write, path::PathBuf};
            fn main() {
                let root = PathBuf::from(std::env::args_os().nth(1).unwrap());
                std::io::stdin().read_line(&mut String::new()).unwrap();
                fs::copy(root.join("catalog"), "out/catalog").unwrap();
                fs::write("out/raw", b"raw").unwrap();
                std::io::stdout().write_all(&fs::read(root.join("response")).unwrap()).unwrap();
            }
        "#,
            )
            .unwrap();
        assert!(rustc.wait().unwrap().success());
        let bridge = ExternalImporterBridge::new_with_scratch_dir(
            root,
            &spec,
            ProjectTrust::Trusted,
            Some(root),
        )
        .unwrap();
        let meta = meta(&spec.tool_id);
        let ctx = ImportContext::new(&meta, "desktop");
        let valid = compile_ron(SOURCE).unwrap();
        let other =
            AssetProductRef::primary("0193a100-1111-7000-8000-000000000002".parse().unwrap());
        for named in [false, true] {
            for (payload, deps, expected) in [
                (valid.as_slice(), vec![], None),
                (b"bad!", vec![], Some("magic")),
                (&valid, vec![other], Some("forbids product dependencies")),
            ] {
                fs::write(root.join("catalog"), payload).unwrap();
                let mut products = vec![ExternalProducedProduct {
                    name: named.then(|| "sub".into()),
                    kind: "gameplay".into(),
                    path: "catalog".into(),
                    product_dependencies: deps,
                    compression: Default::default(),
                }];
                if named {
                    products.push(ExternalProducedProduct {
                        name: None,
                        kind: "raw".into(),
                        path: "raw".into(),
                        product_dependencies: vec![],
                        compression: Default::default(),
                    });
                }
                let response = ExternalImporterResponse {
                    protocol_version: EXTERNAL_IMPORTER_PROTOCOL_VERSION,
                    status: ExternalToolStatus::Ok,
                    products,
                    dependencies: vec![],
                    diagnostics: vec![],
                    tool_fingerprint: spec.version.clone(),
                };
                fs::write(
                    root.join("response"),
                    serde_json::to_vec(&response).unwrap(),
                )
                .unwrap();
                let result = bridge.import_checked(b"input", &ctx);
                if let Some(message) = expected {
                    let error = result.unwrap_err();
                    assert!(
                        matches!(&error,ExternalToolError::InvalidProductPayload { product, reason, .. } if product.is_primary() != named && reason.contains(message)),
                        "{error}"
                    );
                } else {
                    result.unwrap();
                }
            }
        }
    }
}

#[test]
fn host_override_receipt_never_uses_the_same_id_stock_version() {
    let dir = project("relay.bin", RAW_IMPORTER);
    let root = dir.path();
    let host = |version: &str| {
        let mut registry = ImporterRegistry::new();
        registry
            .register_path_independent_adapter(RAW_IMPORTER, version, |bytes, ctx| {
                Ok(ImportedBundle::primary_only(
                    ctx.source_id(),
                    NpakEntryKind::Raw,
                    bytes.to_vec(),
                    vec![],
                ))
            })
            .unwrap();
        registry
    };
    let registry = host("host.v2");
    cook_project_with_importers(root, ProjectTrust::Untrusted, registry, || false, |_| {}).unwrap();
    verify_bake_archive(root, &root.join("assets")).unwrap();
    let archive = open_bake_archive(root, &root.join("assets"), || false).unwrap();
    let index = nara_cook::source::Inspection::open(root).unwrap();
    archive
        .record_dependencies(&index, ID.parse().unwrap(), &mut Default::default())
        .unwrap();
    for version in ["host.v2", "host.v3"] {
        let manifest = nara_cook::project::read_manifest_config(root).unwrap();
        let index =
            nara_cook::project::AuthoringSession::with_importers(root, manifest, host(version))
                .unwrap()
                .inspect()
                .unwrap();
        let result =
            archive.record_dependencies(&index, ID.parse().unwrap(), &mut Default::default());
        if version == "host.v2" {
            result.unwrap();
        } else {
            assert!(matches!(result, Err(DeliveryError::RecookRequired(_))));
        }
    }
}
