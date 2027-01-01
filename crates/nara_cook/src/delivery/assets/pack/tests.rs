use std::fs;

use super::*;
use crate::process::ProjectTrust;
use crate::project::AuthoringSession;
use nara_reflect::ComponentSchemaCatalog;

#[test]
fn external_and_cache_admission_agree_on_every_wire_kind() {
    use crate::external_importer::response::admit_payload;
    let root = tempfile::tempdir().unwrap();
    let assets = root.path().join("assets");
    fs::create_dir(&assets).unwrap();
    let id: AssetId = "0193a100-1111-7000-8000-000000000001".parse().unwrap();
    fs::write(
        root.path().join("nara.toml"),
        "[project]\nname='Kinds'\nversion='1.0.0'\n",
    )
    .unwrap();
    fs::write(assets.join("test.bin"), b"bytes").unwrap();
    fs::write(
        assets.join("test.bin.meta"),
        format!(r#"AssetMeta(id:"{id}",importer:"nara.raw",settings:())"#),
    )
    .unwrap();
    let session = AuthoringSession::open(root.path()).unwrap();
    let cooker = Cooker::open(
        &session,
        None,
        ProjectTrust::Untrusted.into(),
        ComponentSchemaCatalog::default(),
    )
    .unwrap();
    let source = cooker.asset(id).unwrap();
    let reference = AssetProductRef::primary(id);
    let pack = |kind, bytes: &[u8]| {
        cooker.pack_product(
            source,
            ImportedProduct::new(reference, kind, bytes.to_vec(), vec![]),
            &mut ProductLinks::default(),
            &mut || false,
        )
    };
    let custom = NpakEntryKind::custom("studio.test").unwrap();
    let builtin = (1..=38)
        .chain([40, 41])
        .map(|tag| NpakEntryKind::from_wire(tag).unwrap());
    assert!(NpakEntryKind::from_wire(39).is_none());
    for kind in builtin.chain([custom, nara_asset::convex_hull::convex_collision_kind()]) {
        let corrupt = b"\xffinvalid";
        let external = admit_payload(reference, kind, corrupt, &[]);
        let cached = pack(kind, corrupt);
        assert_eq!(external.is_ok(), cached.is_ok(), "{kind:?}");
        assert_eq!(
            cached.is_ok(),
            kind == NpakEntryKind::Raw || kind == custom,
            "{kind:?}"
        );
    }
    // A deferred edge is still evidence for a pre-cache cycle, but cannot force boot residency.
    let target: AssetId = "0193a100-1111-7000-8000-000000000002".parse().unwrap();
    let table = nara_content::table::DataTableSource::from_ron(&format!(
        r#"(
        version:1,table_id:"links",primary_key:"id",
        columns:[(name:"id",kind:String),(name:"target",kind:AssetRef)],
        rows:[{{"id":"one","target":"{target}"}}],
    )"#
    ))
    .unwrap()
    .into_table()
    .encode_cooked()
    .unwrap();
    let external = admit_payload(reference, NpakEntryKind::DataTable, &table, &[]).unwrap();
    let cached = pack(NpakEntryKind::DataTable, &table).unwrap();
    assert!(cached.dependencies.is_empty());
    assert_eq!(
        cached.deferred_dependencies,
        [AssetProductRef::primary(target)]
    );
    assert_eq!(external.refs.deferred, cached.deferred_dependencies);
}

#[cfg(feature = "gameplay")]
#[test]
fn metadata_inspection_validates_gameplay_payloads_and_dependencies() {
    use nara_asset::{GAMEPLAY_IMPORTER, ImportedBundle, ImporterRegistry};

    let root = tempfile::tempdir().unwrap();
    let assets = root.path().join("assets");
    fs::create_dir(&assets).unwrap();
    let id: AssetId = "0193a100-1111-7000-8000-000000000001".parse().unwrap();
    fs::write(
        root.path().join("nara.toml"),
        "[project]\nname='Game'\nversion='1.0.0'\n",
    )
    .unwrap();
    fs::write(assets.join("relay.gameplay.ron"), "()").unwrap();
    fs::write(
        assets.join("relay.gameplay.ron.meta"),
        format!(r#"AssetMeta(id:"{id}",importer:"{GAMEPLAY_IMPORTER}",settings:())"#),
    )
    .unwrap();
    let session = AuthoringSession::open(root.path()).unwrap();
    let bytes =
        nara_gameplay::encode_cooked(&nara_gameplay::fixture::sample_catalog_spec()).unwrap();
    for (bytes, dependencies, expected) in [
        (b"bad!".to_vec(), vec![], "magic"),
        (
            bytes,
            vec![AssetProductRef::named(id, "other").unwrap()],
            "forbids product dependencies",
        ),
    ] {
        let mut cooker = Cooker::open(
            &session,
            None,
            ProjectTrust::Untrusted.into(),
            ComponentSchemaCatalog::default(),
        )
        .unwrap();
        let mut registry = ImporterRegistry::new();
        registry
            .register_path_independent_adapter(GAMEPLAY_IMPORTER, expected, move |_, ctx| {
                Ok(ImportedBundle::primary_only(
                    ctx.source_id(),
                    NpakEntryKind::Gameplay,
                    bytes.clone(),
                    dependencies.clone(),
                ))
            })
            .unwrap();
        cooker.importers = std::sync::Arc::new(registry);
        let mut diagnostics = Vec::new();
        cooker
            .inspect_products(
                &[],
                &[id],
                &mut diagnostics,
                InspectionMode::MetadataOnly,
                &mut || false,
            )
            .unwrap();
        assert!(
            diagnostics.iter().any(|d| d.message.contains(expected)),
            "{diagnostics:?}"
        );
    }
}

#[cfg(feature = "ai")]
#[test]
fn ai_pack_checks_cached_products_and_preserves_lints() {
    use crate::ai::{AiCookMode, FIXTURE};
    use nara_asset::{ImportedBundle, ImporterRegistry};
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("assets");
    fs::create_dir(&dir).unwrap();
    let id: AssetId = "0193a100-1111-7000-8000-000000000001".parse().unwrap();
    fs::write(
        root.path().join("nara.toml"),
        "[project]\nname='AI'\nversion='1.0.0'\n",
    )
    .unwrap();
    fs::write(dir.join("guard.ai.ron"), FIXTURE).unwrap();
    fs::write(
        dir.join("guard.ai.ron.meta"),
        format!(r#"AssetMeta(id:"{id}",importer:"nara.ai",settings:())"#),
    )
    .unwrap();
    let session = AuthoringSession::open(root.path()).unwrap();
    let open = || {
        let mut policy: crate::delivery::CookPolicy = ProjectTrust::Untrusted.into();
        policy.use_import_cache = true;
        Cooker::open(&session, None, policy, ComponentSchemaCatalog::default()).unwrap()
    };
    for hits in [0, 1] {
        let mut cooker = open();
        let pack = cooker.build_pack(&[], &[id], &mut || false).unwrap();
        assert_eq!(
            pack.products[&AssetProductRef::primary(id)].kind,
            NpakEntryKind::AiBundle
        );
        assert_eq!(cooker.cache_hits, hits);
        assert!(
            cooker
                .scene_diagnostics()
                .iter()
                .any(|d| d.code.ends_with("UnusedQuotaPool") && d.asset_id == Some(id))
        );
    }
    // A faulty adapter can populate the cache before the product check fails.
    // Its second invocation must hit that cache and still reject the symbols.
    for (version, kind, expected) in [
        ("fixture.tampered", NpakEntryKind::AiBundle, "DEBUG_SYMBOLS"),
        (
            "fixture.raw",
            NpakEntryKind::Raw,
            "must emit AiBundle, found Raw",
        ),
    ] {
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        for _ in 0..2 {
            let mut cooker = open();
            let mut registry = ImporterRegistry::new();
            let count = calls.clone();
            registry
                .register_path_independent_adapter(
                    nara_asset::AI_IMPORTER,
                    version,
                    move |src, ctx| {
                        count.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        let bytes = if kind == NpakEntryKind::Raw {
                            src.to_vec()
                        } else {
                            crate::ai::compile(src, AiCookMode::DevelopmentWithSymbols)
                                .unwrap()
                                .0
                        };
                        Ok(ImportedBundle::primary_only(
                            ctx.source_id(),
                            kind,
                            bytes,
                            vec![],
                        ))
                    },
                )
                .unwrap();
            cooker.importers = std::sync::Arc::new(registry);
            let err = cooker.build_pack(&[], &[id], &mut || false).err().unwrap();
            assert!(err.to_string().contains(expected), "{err}");
        }
        assert_eq!(calls.load(std::sync::atomic::Ordering::Relaxed), 1);
    }
}

fn check_budget(bytes: usize, entries: usize, expected: &str) {
    let project = tempfile::tempdir().unwrap();
    let assets = project.path().join("assets");
    fs::create_dir(&assets).unwrap();
    let ids = [
        "0193f300-657f-7000-8000-000000000101".parse().unwrap(),
        "0193f300-657f-7000-8000-000000000102".parse().unwrap(),
    ];
    for (index, id) in ids.iter().enumerate() {
        fs::write(assets.join(format!("{index}.bin")), b"raw").unwrap();
        fs::write(
            assets.join(format!("{index}.bin.meta")),
            format!("AssetMeta(id: \"{id}\", importer: \"nara.raw\", settings: ())"),
        )
        .unwrap();
    }
    fs::write(
        project.path().join("nara.toml"),
        "[project]\nname='Test'\nversion='1.0.0'\n",
    )
    .unwrap();
    let mut cooker = Cooker::open(
        &AuthoringSession::open(project.path()).unwrap(),
        None,
        ProjectTrust::Untrusted.into(),
        ComponentSchemaCatalog::default(),
    )
    .unwrap();
    cooker.limits = CookPackLimits {
        max_total_bytes: 6,
        max_pack_bytes: 3,
        max_entries: 1,
    };
    assert_eq!(
        cooker.build_pack(&[], &ids, &mut || false).unwrap().len(),
        2
    );
    let mut diagnostics = Vec::new();
    cooker
        .walk_products(
            &[],
            &ids,
            None,
            &mut || false,
            PackBudget {
                bytes,
                entries,
                max_product_dependencies: MAX_PRODUCT_DEPENDENCIES,
                dependency_edges: MAX_PACK_DEPENDENCY_EDGES,
            },
            Some((InspectionMode::MetadataOnly, &mut diagnostics)),
        )
        .unwrap();
    assert_eq!(diagnostics.len(), 1);
    assert!(diagnostics[0].message.contains(expected));
    let mut wrong = Vec::new();
    cooker
        .inspect_products(
            &ids[..1],
            &[],
            &mut wrong,
            InspectionMode::MetadataOnly,
            &mut || false,
        )
        .unwrap();
    assert!(
        wrong
            .iter()
            .any(|d| d.message.contains("Scene") && d.message.contains("Raw")),
        "{wrong:?}"
    );
    match cooker.build_pack_with_budget(
        &[],
        &ids,
        None,
        &mut || false,
        PackBudget {
            bytes,
            entries,
            max_product_dependencies: MAX_PRODUCT_DEPENDENCIES,
            dependency_edges: MAX_PACK_DEPENDENCY_EDGES,
        },
    ) {
        Err(DeliveryError::Asset { id, path, message }) => {
            assert_eq!(id, ids[1]);
            assert_eq!(path, "assets/1.bin");
            assert!(message.contains(expected), "{message}");
        }
        _ => panic!("expected a structured budget failure for the second asset"),
    }
}

#[test]
fn metadata_checks_image_settings_before_opening_pixels() {
    let project = tempfile::tempdir().unwrap();
    let assets = project.path().join("assets");
    fs::create_dir(&assets).unwrap();
    let id = "0193f300-657f-7000-8000-000000000101".parse().unwrap();
    fs::write(assets.join("test.png"), b"invalid").unwrap();
    fs::write(assets.join("test.png.meta"), format!(r#"AssetMeta(id: "{id}", importer: "nara.image", settings: (srgb:true, normal_map:true))"#)).unwrap();
    fs::write(
        project.path().join("nara.toml"),
        "[project]\nname='Test'\nversion='1.0.0'\n",
    )
    .unwrap();
    let cooker = Cooker::open(
        &AuthoringSession::open(project.path()).unwrap(),
        None,
        ProjectTrust::Untrusted.into(),
        ComponentSchemaCatalog::default(),
    )
    .unwrap();
    let error = cooker.inspect_leaf(cooker.asset(id).unwrap()).unwrap_err();
    assert!(
        error.to_string().to_lowercase().contains("normal"),
        "{error}"
    );
}

#[test]
fn cook_enforces_cumulative_payload_bytes() {
    check_budget(5, 2, "payload byte budget");
}

#[test]
fn cook_enforces_cumulative_entry_count() {
    check_budget(6, 1, "entry budget");
}

#[test]
fn metadata_only_shortcuts_character_products_while_traversing_pose_db_dependencies() {
    use nara_asset::{ImportedBundle, ImporterRegistry};

    let project = tempfile::tempdir().unwrap();
    let assets = project.path().join("assets");
    fs::create_dir(&assets).unwrap();
    let db_id: AssetId = "0193f300-657f-7000-8000-000000000201".parse().unwrap();
    let hot_id: AssetId = "0193f300-657f-7000-8000-000000000202".parse().unwrap();
    let rig_id: AssetId = "0193f300-657f-7000-8000-000000000203".parse().unwrap();
    let missing_hot: AssetId = "0193f300-657f-7000-8000-000000000204".parse().unwrap();

    for (name, id, importer) in [
        ("db.bin", db_id, "fixture.db"),
        ("hot.bin", hot_id, "fixture.hot"),
        ("rig.bin", rig_id, "fixture.rig"),
    ] {
        fs::write(assets.join(name), b"x").unwrap();
        fs::write(
            assets.join(format!("{name}.meta")),
            format!(r#"AssetMeta(id: "{id}", importer: "{importer}", settings: ())"#),
        )
        .unwrap();
    }
    fs::write(
        project.path().join("nara.toml"),
        "[project]\nname='Test'\nversion='1.0.0'\n",
    )
    .unwrap();

    let make_importers = |version: &'static str, db_dep: AssetId| {
        let mut importers = ImporterRegistry::new();
        importers
            .register_path_independent_adapter("fixture.db", version, move |_, ctx| {
                Ok(ImportedBundle::primary_only(
                    ctx.source_id(),
                    NpakEntryKind::PoseDatabase,
                    // Deliberately invalid PDB0 bytes prove MetadataOnly skips payload validation.
                    b"not-a-pdb0".to_vec(),
                    vec![AssetProductRef::primary(db_dep)],
                ))
            })
            .unwrap();
        importers
            .register_path_independent_adapter("fixture.hot", version, |_, ctx| {
                Ok(ImportedBundle::primary_only(
                    ctx.source_id(),
                    NpakEntryKind::SkeletalClip,
                    b"not-a-pclip".to_vec(),
                    Vec::new(),
                ))
            })
            .unwrap();
        importers
            .register_path_independent_adapter("fixture.rig", version, |_, ctx| {
                Ok(ImportedBundle::primary_only(
                    ctx.source_id(),
                    NpakEntryKind::CharacterRig,
                    b"not-an-nchr".to_vec(),
                    Vec::new(),
                ))
            })
            .unwrap();
        importers
    };

    let session = AuthoringSession::open(project.path()).unwrap();
    let mut cooker = Cooker::open(
        &session,
        None,
        ProjectTrust::Untrusted.into(),
        ComponentSchemaCatalog::default(),
    )
    .unwrap();
    cooker.cache = None;
    cooker.importers = std::sync::Arc::new(make_importers("v1", hot_id));
    let mut diagnostics = Vec::new();
    cooker
        .inspect_products(
            &[],
            &[db_id, rig_id],
            &mut diagnostics,
            InspectionMode::MetadataOnly,
            &mut || false,
        )
        .unwrap();
    assert!(diagnostics.is_empty(), "{diagnostics:?}");

    cooker.importers = std::sync::Arc::new(make_importers("v2", missing_hot));
    let mut missing_diags = Vec::new();
    cooker
        .inspect_products(
            &[],
            &[db_id],
            &mut missing_diags,
            InspectionMode::MetadataOnly,
            &mut || false,
        )
        .unwrap();
    assert!(
        missing_diags
            .iter()
            .any(|d| d.message.contains(&missing_hot.to_string())),
        "expected missing hot clip dependency diagnostic, got {missing_diags:?}"
    );
}

#[cfg(feature = "baozi-importer")]
#[test]
fn metadata_only_extracts_pose_database_embedded_hot_clips() {
    use nara_asset::{AssetMeta, ImportContext, ImportedBundle, ImporterRegistry};

    let project = tempfile::tempdir().unwrap();
    let assets = project.path().join("assets");
    fs::create_dir(&assets).unwrap();
    let db_id: AssetId = "0193f300-657f-7000-8000-000000000211".parse().unwrap();
    let hot_id: AssetId = "0193f300-657f-7000-8000-000000000212".parse().unwrap();
    let missing_hot: AssetId = "0193f300-657f-7000-8000-000000000213".parse().unwrap();

    for (name, id, importer) in [
        ("db.bin", db_id, "fixture.db"),
        ("hot.bin", hot_id, "fixture.hot"),
    ] {
        fs::write(assets.join(name), b"x").unwrap();
        fs::write(
            assets.join(format!("{name}.meta")),
            format!(r#"AssetMeta(id: "{id}", importer: "{importer}", settings: ())"#),
        )
        .unwrap();
    }
    fs::write(
        project.path().join("nara.toml"),
        "[project]\nname='PoseDbEmbedded'\nversion='1.0.0'\n",
    )
    .unwrap();

    let glb =
        include_bytes!("../../../../tests/fixtures/baozi_extended/RiggedSimple/RiggedSimple.glb");
    let baozi_meta = AssetMeta::from_ron(format!(
        r#"AssetMeta(id: "{db_id}", importer: "nara.baozi", settings: ())"#
    ))
    .unwrap();
    let baozi_path = AssetSourcePath::new("assets/rigged.glb").unwrap();
    let baozi_ctx = ImportContext::new(&baozi_meta, "test").with_source_path(&baozi_path);
    let cooked_pose = nara_import_baozi::cook_pose_database(glb, &baozi_ctx, None).unwrap();
    let base_db =
        nara_animation::PoseDatabaseAsset::from_bytes(cooked_pose.database_product.bytes).unwrap();

    let make_importers = |hot_target: AssetId| {
        let npdb_bytes = base_db
            .clone()
            .with_hot_clips(vec![AssetProductRef::primary(hot_target)])
            .unwrap()
            .encode_cooked()
            .unwrap();
        let mut importers = ImporterRegistry::new();
        importers
            .register_path_independent_adapter("fixture.db", "v1", move |_, ctx| {
                // Empty product.dependencies: hot clip ref exists ONLY inside embedded NPDB!
                Ok(ImportedBundle::primary_only(
                    ctx.source_id(),
                    NpakEntryKind::PoseDatabase,
                    npdb_bytes.clone(),
                    Vec::new(),
                ))
            })
            .unwrap();
        importers
            .register_path_independent_adapter("fixture.hot", "v1", |_, ctx| {
                Ok(ImportedBundle::primary_only(
                    ctx.source_id(),
                    NpakEntryKind::SkeletalClip,
                    b"not-checked-in-metadata-only".to_vec(),
                    Vec::new(),
                ))
            })
            .unwrap();
        importers
    };

    let session = AuthoringSession::open(project.path()).unwrap();
    let mut cooker = Cooker::open(
        &session,
        None,
        ProjectTrust::Untrusted.into(),
        ComponentSchemaCatalog::default(),
    )
    .unwrap();
    cooker.cache = None;
    cooker.importers = std::sync::Arc::new(make_importers(hot_id));
    let mut ok_diags = Vec::new();
    cooker
        .inspect_products(
            &[],
            &[db_id],
            &mut ok_diags,
            InspectionMode::MetadataOnly,
            &mut || false,
        )
        .unwrap();
    assert!(ok_diags.is_empty(), "{ok_diags:?}");

    cooker.importers = std::sync::Arc::new(make_importers(missing_hot));
    let mut missing_diags = Vec::new();
    cooker
        .inspect_products(
            &[],
            &[db_id],
            &mut missing_diags,
            InspectionMode::MetadataOnly,
            &mut || false,
        )
        .unwrap();
    assert!(
        missing_diags
            .iter()
            .any(|d| d.message.contains(&missing_hot.to_string())),
        "MetadataOnly must traverse embedded NPDB hot_clips, got {missing_diags:?}"
    );
}

#[test]
fn rejects_self_ref_cycles_budgets_and_validates_on_nic1_cache_hits() {
    use nara_asset::{ImportedBundle, ImportedProduct, ImporterRegistry};
    use nara_content::table::DataTableSource;

    let project = tempfile::tempdir().unwrap();
    let assets = project.path().join("assets");
    fs::create_dir(&assets).unwrap();
    let id_a: AssetId = "0193f300-657f-7000-8000-000000000301".parse().unwrap();
    let id_b: AssetId = "0193f300-657f-7000-8000-000000000302".parse().unwrap();
    let id_c: AssetId = "0193f300-657f-7000-8000-000000000303".parse().unwrap();
    let id_d: AssetId = "0193f300-657f-7000-8000-000000000304".parse().unwrap();
    for (name, id, importer) in [
        ("a.bin", id_a, "fixture.a"),
        ("b.bin", id_b, "fixture.b"),
        ("c.bin", id_c, "fixture.c"),
        ("d.bin", id_d, "fixture.d"),
    ] {
        fs::write(assets.join(name), name.as_bytes()).unwrap();
        fs::write(
            assets.join(format!("{name}.meta")),
            format!(r#"AssetMeta(id: "{id}", importer: "{importer}", settings: ())"#),
        )
        .unwrap();
    }
    fs::write(
        project.path().join("nara.toml"),
        "[project]\nname='GraphTest'\nversion='1.0.0'\n",
    )
    .unwrap();

    let ref_a = AssetProductRef::primary(id_a);
    let ref_b = AssetProductRef::primary(id_b);
    let ref_c = AssetProductRef::primary(id_c);
    let ref_d = AssetProductRef::primary(id_d);
    let sub_a = AssetProductRef::named(id_a, "sub").unwrap();

    let open_cooker = |importers: ImporterRegistry, use_cache: bool| {
        let session = AuthoringSession::open(project.path()).unwrap();
        let mut policy: crate::delivery::CookPolicy = ProjectTrust::Untrusted.into();
        policy.use_import_cache = use_cache;
        let mut cooker =
            Cooker::open(&session, None, policy, ComponentSchemaCatalog::default()).unwrap();
        cooker.importers = std::sync::Arc::new(importers);
        cooker
    };

    // 1. Self-reference on ImportedProduct.dependencies (both Cook and MetadataOnly).
    let mut self_ref_importers = ImporterRegistry::new();
    self_ref_importers
        .register_path_independent_adapter("fixture.a", "v-self", move |_, ctx| {
            Ok(ImportedBundle::primary_only(
                ctx.source_id(),
                NpakEntryKind::Raw,
                b"a".to_vec(),
                vec![ref_a],
            ))
        })
        .unwrap();
    let mut cooker = open_cooker(self_ref_importers, false);
    let err = cooker
        .build_pack(&[], &[id_a], &mut || false)
        .err()
        .unwrap();
    assert!(
        err.to_string().contains("depends on itself"),
        "expected self-ref error, got {err}"
    );
    let mut diags = Vec::new();
    cooker
        .inspect_products(
            &[],
            &[id_a],
            &mut diags,
            InspectionMode::MetadataOnly,
            &mut || false,
        )
        .unwrap();
    assert!(
        diags
            .iter()
            .any(|d| d.message.contains("depends on itself")),
        "expected self-ref diagnostic in MetadataOnly, got {diags:?}"
    );

    // 2. Same-bundle cycle (A -> A#sub -> A).
    let mut same_bundle_importers = ImporterRegistry::new();
    same_bundle_importers
        .register_path_independent_adapter("fixture.a", "v-bundle-cycle", move |_, ctx| {
            let primary = ImportedProduct::new(
                AssetProductRef::primary(ctx.source_id()),
                NpakEntryKind::Raw,
                b"primary".to_vec(),
                vec![sub_a],
            );
            let sub = ImportedProduct::new(sub_a, NpakEntryKind::Raw, b"sub".to_vec(), vec![ref_a]);
            ImportedBundle::new(primary, vec![sub])
        })
        .unwrap();
    let mut cooker = open_cooker(same_bundle_importers, false);
    let err = cooker
        .build_pack(&[], &[id_a], &mut || false)
        .err()
        .unwrap();
    let msg = err.to_string();
    assert!(
        msg.contains("product dependency cycle")
            && msg.contains(&ref_a.to_string())
            && msg.contains(&sub_a.to_string()),
        "expected same-bundle cycle error, got {msg}"
    );

    // 3. Cross-source cycle (A -> B -> C -> A) AND NIC1 cache hit validation!
    // First cook A -> B -> C (acyclic) into NIC1 so A and B are warm cache entries.
    let build_chain_importers = |c_version: &'static str, c_deps: Vec<AssetProductRef>| {
        let mut reg = ImporterRegistry::new();
        reg.register_path_independent_adapter("fixture.a", "v-cache-1", move |_, ctx| {
            Ok(ImportedBundle::primary_only(
                ctx.source_id(),
                NpakEntryKind::Raw,
                b"a".to_vec(),
                vec![ref_b],
            ))
        })
        .unwrap();
        reg.register_path_independent_adapter("fixture.b", "v-cache-1", move |_, ctx| {
            Ok(ImportedBundle::primary_only(
                ctx.source_id(),
                NpakEntryKind::Raw,
                b"b".to_vec(),
                vec![ref_c],
            ))
        })
        .unwrap();
        reg.register_path_independent_adapter("fixture.c", c_version, move |_, ctx| {
            Ok(ImportedBundle::primary_only(
                ctx.source_id(),
                NpakEntryKind::Raw,
                b"c".to_vec(),
                c_deps.clone(),
            ))
        })
        .unwrap();
        reg
    };
    let mut cooker = open_cooker(build_chain_importers("v-acyclic", vec![]), true);
    assert_eq!(
        cooker
            .build_pack(&[], &[id_a], &mut || false)
            .unwrap()
            .len(),
        3
    );
    assert_eq!((cooker.cache_hits, cooker.cache_misses), (0, 3));

    // Now C introduces a back-edge C -> A while A and B come straight from NIC1 cache hits.
    let mut cooker = open_cooker(build_chain_importers("v-cyclic", vec![ref_a]), true);
    let err = cooker
        .build_pack(&[], &[id_a], &mut || false)
        .err()
        .unwrap();
    assert_eq!(cooker.cache_hits, 2, "A and B must have hit NIC1");
    assert_eq!(cooker.cache_misses, 1, "only C should have missed NIC1");
    let msg = err.to_string();
    assert!(
        msg.contains("product dependency cycle")
            && msg.contains(&ref_a.to_string())
            && msg.contains(&ref_b.to_string())
            && msg.contains(&ref_c.to_string()),
        "expected cross-source cycle on NIC1 hit, got {msg}"
    );

    // 4. Mixed hard + deferred cycle (DataTable A --deferred--> B --hard--> A).
    let table = DataTableSource::from_ron(&format!(
        r#"(
            version: 1,
            table_id: "links",
            primary_key: "id",
            columns: [(name: "id", kind: String), (name: "target", kind: AssetRef)],
            rows: [{{"id": "row1", "target": "{id_b}"}}],
        )"#
    ))
    .unwrap()
    .into_table();
    let table_bytes = table.encode_cooked().unwrap();
    let mut deferred_cycle = ImporterRegistry::new();
    deferred_cycle
        .register_path_independent_adapter("fixture.a", "v-def-1", move |_, ctx| {
            Ok(ImportedBundle::primary_only(
                ctx.source_id(),
                NpakEntryKind::DataTable,
                table_bytes.clone(),
                vec![],
            ))
        })
        .unwrap();
    deferred_cycle
        .register_path_independent_adapter("fixture.b", "v-def-1", move |_, ctx| {
            Ok(ImportedBundle::primary_only(
                ctx.source_id(),
                NpakEntryKind::Raw,
                b"b".to_vec(),
                vec![ref_a],
            ))
        })
        .unwrap();
    let mut cooker = open_cooker(deferred_cycle, false);
    let err = cooker
        .build_pack(&[], &[id_a], &mut || false)
        .err()
        .unwrap();
    assert!(
        err.to_string().contains("product dependency cycle"),
        "expected deferred+hard cycle error, got {err}"
    );

    // 5. Order-preserving deduplication + hard-over-deferred precedence + budgets.
    let mut order_importers = ImporterRegistry::new();
    order_importers
        .register_path_independent_adapter("fixture.a", "v-order", move |_, ctx| {
            Ok(ImportedBundle::primary_only(
                ctx.source_id(),
                NpakEntryKind::Raw,
                b"a".to_vec(),
                vec![ref_d, ref_b, ref_d, ref_c, ref_b],
            ))
        })
        .unwrap();
    for (importer, byte) in [
        ("fixture.b", b"b"),
        ("fixture.c", b"c"),
        ("fixture.d", b"d"),
    ] {
        order_importers
            .register_path_independent_adapter(importer, "v-order", move |_, ctx| {
                Ok(ImportedBundle::primary_only(
                    ctx.source_id(),
                    NpakEntryKind::Raw,
                    byte.to_vec(),
                    vec![],
                ))
            })
            .unwrap();
    }
    let mut cooker = open_cooker(order_importers.clone(), false);
    let pack = cooker.build_pack(&[], &[id_a], &mut || false).unwrap();
    assert_eq!(
        pack.products[&ref_a].dependencies,
        vec![ref_d, ref_b, ref_c],
        "deduplication must preserve positional order without sorting"
    );

    // Hard-over-deferred precedence check.
    let mut hard = vec![ref_c, ref_b, ref_c];
    let mut deferred = vec![ref_b, ref_d, ref_d];
    dedup_preserve_order(cooker.asset(id_a).unwrap(), ref_a, &mut hard, &mut deferred).unwrap();
    assert_eq!(hard, vec![ref_c, ref_b]);
    assert_eq!(deferred, vec![ref_d]);

    // Per-product dependency budget check.
    let mut cooker = open_cooker(order_importers.clone(), false);
    let err = cooker
        .build_pack_with_budget(
            &[],
            &[id_a],
            None,
            &mut || false,
            PackBudget {
                bytes: DEFAULT_COOK_TOTAL_BYTES,
                entries: MAX_NPAK_ENTRIES,
                max_product_dependencies: 2,
                dependency_edges: MAX_PACK_DEPENDENCY_EDGES,
            },
        )
        .err()
        .unwrap();
    assert!(
        err.to_string().contains("per-product limit"),
        "expected per-product budget error, got {err}"
    );

    // Per-pack dependency edge budget check.
    let mut cooker = open_cooker(order_importers, false);
    let err = cooker
        .build_pack_with_budget(
            &[],
            &[id_a],
            None,
            &mut || false,
            PackBudget {
                bytes: DEFAULT_COOK_TOTAL_BYTES,
                entries: MAX_NPAK_ENTRIES,
                max_product_dependencies: MAX_PRODUCT_DEPENDENCIES,
                dependency_edges: 2,
            },
        )
        .err()
        .unwrap();
    assert!(
        err.to_string().contains("dependency edge budget"),
        "expected per-pack dependency edge budget error, got {err}"
    );
}

#[test]
fn missing_segment_and_boot_products_fail_before_writing() {
    let pack = Pack {
        policy: Default::default(),
        limits: CookPackLimits::default(),
        products: BTreeMap::new(),
        paths: BTreeMap::new(),
        pso_manifest: None,
        pso_manifest_cooked: None,
    };
    let key = AssetProductRef::primary("0193a100-1111-7000-8000-000000000001".parse().unwrap());
    let mut output = std::io::Cursor::new(Vec::new());
    for result in [
        pack.check_segment([key].iter(), None),
        pack.write(&mut output, None, &[key], ArchiveKind::Standalone),
    ] {
        assert!(matches!(result,Err(NpakError::NotFound(missing)) if missing==key));
    }
    assert!(output.into_inner().is_empty());
}
