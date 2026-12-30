use super::*;
use krisix::prelude::{KRISIXBN_MAGIC, SectionFlags, SectionWriter};
use krisix_spatial::FieldLayoutSkew;
use nara_asset::{AssetMeta, ImportContext};

const SOURCE: &str = r#"(
    schema:1,channels:1,cadence:1,optimize_scope_action_order:true,
    scopes:[(name:"root",actions:[0],transitions:[(event:5,to:1)]),
        (name:"alert",parent:Some(0),actions:[0])],
    quota_pools:[(name:"guards",capacity:2)],
    actions:[(name:"guard",channel:0,priority:3,weight:Some(0.8),aggregation:Minimum,
        resource_mask:2,delivery:DeduplicatedEdge,quota:Some((pool:0,lease_ticks:2)),
        considerations:[(input:1,curve:Linear(y0:0.0,y1:1.0))])],
    spatial:Some((chunk_size:8,chunks_x:1,chunks_y:1,floors:1,layers:1)),
    htn:Some((facts:[(name:"ready",initial:Bool(false))],
        tasks:[Compound("plan"),Primitive(name:"step",action:0,
            preconditions:[(fact:0,value:Bool(false))],effects:[(fact:0,value:Bool(true))])],
        methods:[(task:0,subtasks:[1])])),
    crowd:Some((group_limit:1,actions_per_group:2,archetypes:[(name:"guard",actions:[(name:"march",inputs:[1])])])),
)"#;

fn meta() -> AssetMeta {
    AssetMeta::from_ron(
        r#"AssetMeta(id:"0193a100-1111-7000-8000-000000000001",importer:"nara.ai",settings:())"#
            .to_owned(),
    )
    .unwrap()
}

#[test]
fn adversarial_ai_source_is_rejected_before_builder_diagnostic_amplification() {
    let huge_name = "x".repeat(512 * 1024);
    let considerations = "(input:9999,curve:Linear(y0:-1.0,y1:2.0)),".repeat(10_000);
    let source = format!(
        "(schema:1,channels:1,cadence:1,scopes:[(name:\"root\",actions:[0])],actions:[(name:\"{huge_name}\",channel:0,considerations:[{considerations}])],spatial:None,htn:None,crowd:None)"
    );
    assert!(source.len() < 1024 * 1024);
    let started = std::time::Instant::now();
    let result = compile(source.as_bytes(), AiCookMode::Shipping);
    assert!(started.elapsed() < std::time::Duration::from_secs(2));
    let error = result.unwrap_err();
    let total_bytes: usize = error
        .0
        .iter()
        .map(|diagnostic| diagnostic.message.len())
        .sum();
    assert_eq!(error.0.len(), 1);
    assert!(total_bytes < 256);
    assert!(total_bytes <= MAX_AI_DIAGNOSTIC_BYTES);
    assert!(
        error
            .0
            .iter()
            .any(|diagnostic| diagnostic.code == "nara.ai.symbol_limit")
    );
}

#[test]
fn shipping_rejects_spatial_page_pair_overflow() {
    let source = SOURCE.replace(
        "chunk_size:8,chunks_x:1,chunks_y:1,floors:1,layers:1",
        "chunk_size:2,chunks_x:8192,chunks_y:8192,floors:1,layers:8",
    );
    let doc: AiAuthoringDocument = nara_asset::parse_authoring_ron(&source).unwrap();
    let pages = build::grid(doc.spatial.as_ref().unwrap())
        .min_tile_pool_pages()
        .unwrap();
    assert!(pages <= i32::MAX as usize && pages * 2 > i32::MAX as usize);
    let (bytes, _) = compile(source.as_bytes(), AiCookMode::Shipping).unwrap();
    assert!(nara_ai::AiBundleLoader::default().decode(&bytes).is_err());
    assert!(validate_shipping(&bytes).is_err());
}

#[test]
fn diagnostic_count_and_utf8_messages_are_bounded() {
    let source = SOURCE.replace(
        "(input:1,curve:Linear(y0:0.0,y1:1.0))",
        &"(input:1,curve:Linear(y0:-1.0,y1:2.0)),".repeat(1000),
    );
    let report = diagnose(source.as_bytes()).unwrap_err();
    assert_eq!(report.0.len(), MAX_AI_DIAGNOSTICS);
    assert_eq!(
        report
            .0
            .iter()
            .filter(|d| d.code == "nara.ai.diagnostics_truncated")
            .count(),
        1
    );
    assert!(report.0.iter().map(|d| d.message.len()).sum::<usize>() <= MAX_AI_DIAGNOSTIC_BYTES);
    let clipped = failure("syntax", "界".repeat(1024));
    assert_eq!(
        clipped.0[0].message,
        "界".repeat(MAX_AI_DIAGNOSTIC_MESSAGE_BYTES / 3)
    );
    assert_eq!(clipped.0[1].code, "nara.ai.diagnostics_truncated");
    let oversized = SOURCE.replace(
        "(input:1,curve:Linear(y0:0.0,y1:1.0))",
        &"(input:1),".repeat(MAX_AI_CONSIDERATIONS + 1),
    );
    assert_eq!(
        diagnose(oversized.as_bytes()).unwrap_err().0[0].code,
        "nara.ai.structure_limit"
    );
}

#[cfg(target_pointer_width = "64")]
#[test]
fn shipping_rejects_native_grid_too_large_for_wasm() {
    let source = SOURCE.replace("chunks_x:1,chunks_y:1", "chunks_x:2048,chunks_y:2048");
    let (bytes, _) = compile(source.as_bytes(), AiCookMode::Shipping).unwrap();
    assert!(nara_ai::AiBundleLoader::default().decode(&bytes).is_ok());
    assert!(validate_shipping(&bytes).unwrap_err().contains("32-bit"));
}

#[cfg(feature = "delivery")]
#[test]
fn import_cache_isolates_development_symbols() {
    use nara_asset::cook::ImportCache;

    let dir = tempfile::tempdir().unwrap();
    let cache = ImportCache::new(dir.path()).unwrap();
    let meta = meta();
    let ctx = ImportContext::new(&meta, "desktop");
    for (mode, hit) in [
        (AiCookMode::DevelopmentWithSymbols, false),
        (AiCookMode::Shipping, false),
        (AiCookMode::Shipping, true),
        (AiCookMode::DevelopmentWithSymbols, true),
    ] {
        let mut r = ImporterRegistry::new();
        register(&mut r, mode).unwrap();
        let (bundle, cached) = cache
            .get_or_import_bundle(&r, SOURCE.as_bytes(), &ctx)
            .unwrap();
        assert_eq!(hit, cached);
        assert_eq!(
            validate_shipping(&bundle.primary().bytes).is_ok(),
            mode == AiCookMode::Shipping
        );
    }
}

#[test]
fn registered_importer_isolates_development_symbols() {
    let meta = meta();
    let ctx = ImportContext::new(&meta, "desktop");
    for mode in [AiCookMode::DevelopmentWithSymbols, AiCookMode::Shipping] {
        let mut registry = ImporterRegistry::new();
        register(&mut registry, mode).unwrap();
        assert_eq!(
            registry.importer_for_path(
                &nara_asset::AssetSourcePath::new("assets/guard.ai.ron").unwrap()
            ),
            Some(AI_IMPORTER)
        );
        let bundle = registry.import(SOURCE.as_bytes(), &ctx).unwrap();
        let product = bundle.primary();
        assert_eq!(product.kind, NpakEntryKind::AiBundle);
        let bytes = &product.bytes;
        assert_eq!(&bytes[..8], b"KRISIXBN");
        let decoded = decode_bundle(
            bytes,
            &WireLimits::default(),
            DecodeOptions::new().with_spatial(FieldLayoutSkew(0), 4),
        )
        .unwrap();
        assert!(
            decoded.spatial_grid.is_some()
                && decoded.htn_domain.is_some()
                && decoded.crowd_config.is_some()
        );
        assert_eq!(decoded.brain.actions().len(), 1);
        assert_eq!(
            decoded.symbols.is_some(),
            mode == AiCookMode::DevelopmentWithSymbols
        );
        assert_eq!(
            validate_shipping(bytes).is_ok(),
            mode == AiCookMode::Shipping
        );
    }
}

#[test]
fn independent_errors_and_lints_survive_import_diagnostic_expansion() {
    let source = SOURCE
        .replace("channels:1", "channels:0")
        .replace("cadence:1", "cadence:0")
        .replace("actions:[0]", "actions:[]")
        .replace("fact:0", "fact:8")
        .replace(r#"actions:[(name:"march",inputs:[1])]"#, "actions:[]")
        .replace("layers:1", "layers:0");
    let mut registry = ImporterRegistry::new();
    register(&mut registry, AiCookMode::Shipping).unwrap();
    let err = registry
        .import(source.as_bytes(), &ImportContext::new(&meta(), "test"))
        .unwrap_err();
    let entries = crate::diagnostics::extract_import_diagnostics(&err);
    for term in [
        "num_channels",
        "default_cadence_period",
        "UnusedAction",
        "Htn",
        "Crowd",
        "SpatialInvalidGrid",
    ] {
        assert!(
            entries
                .iter()
                .any(|e| e.code.contains(term) || e.message.contains(term)),
            "{term}: {entries:?}"
        );
    }
    let warnings = diagnose(
        SOURCE
            .replace("capacity:2)", r#"capacity:2),(name:"unused",capacity:1)"#)
            .as_bytes(),
    )
    .unwrap();
    assert!(warnings.iter().any(|e| e.code.ends_with("UnusedQuotaPool")));
    let mismatch = diagnose(SOURCE.replace("action:0", "action:7").as_bytes()).unwrap_err();
    assert!(
        mismatch
            .0
            .iter()
            .any(|e| e.code.ends_with("HtnUnknownAction"))
    );
}

#[test]
fn reject_unknown_fields_oversize_and_invalid_envelopes() {
    assert!(
        diagnose(
            SOURCE
                .replace("channel:0", "channel:0,unexpected:true")
                .as_bytes()
        )
        .is_err()
    );
    assert!(diagnose(&vec![0; SOURCE_LIMIT + 1]).is_err());
    assert!(validate_shipping(&vec![0; MAX_BUNDLE + 1]).is_err());
    let (bytes, _) = compile(SOURCE.as_bytes(), AiCookMode::Shipping).unwrap();
    for i in [0, 8, bytes.len() - 1] {
        let mut bad = bytes.clone();
        bad[i] ^= 1;
        assert!(validate_shipping(&bad).is_err());
    }
    assert!(validate_shipping(&bytes[..bytes.len() - 1]).is_err());
    let view =
        EnvelopeView::parse_with_support(&bytes, &WireLimits::default(), |_, _| true).unwrap();
    let core = view.section(SectionKind::CORE).unwrap();
    let mut storage = vec![0; bytes.len() + 256];
    for kind in [
        SectionKind::DEBUG_SYMBOLS,
        SectionKind::SPATIAL_GRID,
        SectionKind::HTN_DOMAIN,
        SectionKind::CROWD_CONFIG,
    ] {
        let mut writer = SectionWriter::new(&mut storage, KRISIXBN_MAGIC, 2).unwrap();
        writer
            .push(SectionKind::CORE, 1, SectionFlags::REQUIRED, core)
            .unwrap();
        let flags = if kind == SectionKind::DEBUG_SYMBOLS {
            SectionFlags::OPTIONAL
        } else {
            SectionFlags::REQUIRED
        };
        writer.push(kind, 99, flags, &[1]).unwrap();
        let err = validate_shipping(writer.finish().unwrap()).unwrap_err();
        if kind == SectionKind::DEBUG_SYMBOLS {
            assert!(err.contains("DEBUG_SYMBOLS"));
        }
    }
    let mut writer = SectionWriter::new(&mut storage, KRISIXBN_MAGIC, 1).unwrap();
    writer
        .push(
            SectionKind::SPATIAL_GRID,
            1,
            SectionFlags::REQUIRED,
            view.section(SectionKind::SPATIAL_GRID).unwrap(),
        )
        .unwrap();
    assert!(validate_shipping(writer.finish().unwrap()).is_err());
}

#[cfg(feature = "delivery")]
fn cooked_project() -> (tempfile::TempDir, std::path::PathBuf) {
    use std::fs;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let assets = root.join("assets");
    fs::create_dir(&assets).unwrap();
    fs::write(
        root.join("nara.toml"),
        format!(
            "[project]\nname='AI'\nversion='1.0.0'\n[delivery]\nassets=['{}']\n",
            meta().id()
        ),
    )
    .unwrap();
    fs::write(assets.join("guard.ai.ron"), SOURCE).unwrap();
    fs::write(assets.join("guard.ai.ron.meta"), meta().as_ron()).unwrap();
    let report = crate::delivery::cook_project(
        root,
        crate::process::ProjectTrust::Untrusted,
        || false,
        |_| {},
    )
    .unwrap();
    (dir, report.archive)
}

#[cfg(feature = "delivery")]
#[test]
fn ai_archive_receipt_rejects_changed_builtin_version() {
    use crate::delivery::verify_bake_archive;
    let (dir, archive) = cooked_project();
    let root = dir.path();
    let assets = root.join("assets");
    verify_bake_archive(root, &assets).unwrap();
    let path = archive.with_file_name("game.npak.receipt.json");
    let receipt = std::fs::read_to_string(&path).unwrap();
    let version = AiCookMode::Shipping.version();
    assert!(receipt.contains(version));
    std::fs::write(path, receipt.replace(version, "obsolete.ai")).unwrap();
    let err = verify_bake_archive(root, &assets).err().unwrap();
    assert!(
        err.to_string().contains("'nara.ai' version changed"),
        "{err}"
    );
}

#[cfg(feature = "delivery")]
#[test]
fn cooked_project_runs_all_ai_sections_from_npak() {
    use krisix::prelude::*;
    use krisix_htn::prelude::{PlannerLimits, ReplanMode, TaskId};
    use krisix_spatial::prelude::*;
    use nara_ai::{
        AiAgent, AiInputs, AiReadView, AiRuntime, CrowdAiWorld, CrowdMotion, SpatialAiWorld,
        krisix_crowd::prelude::*,
    };
    let _fp = DeterministicFpGuard::enter();
    let (_dir, path) = cooked_project();
    let archive = nara_asset::cooked::NpakArchive::open(path).unwrap();
    let bytes = archive
        .read_kind(meta().id(), NpakEntryKind::AiBundle)
        .unwrap();
    let bundle = nara_ai::AiBundleLoader::default().decode(&bytes).unwrap();
    let config = KernelConfig::for_brain(&bundle.brain, 8, 2);
    let mut rt = AiRuntime::new(bundle.brain, config, 1, 4).unwrap();
    let agent = AgentId(1);
    rt.sync_agents([AiAgent::new(agent, PhaseSlot(0))]).unwrap();
    rt.configure_htn(
        bundle.domain.unwrap(),
        PlannerLimits {
            max_depth: 4,
            max_frames: 8,
            max_facts: 1,
            max_expansions: 16,
            max_plan_steps: 4,
            max_undo_entries: 4,
        },
    )
    .unwrap();
    rt.planner_mut(agent)
        .unwrap()
        .begin_plan(TaskId(0), Tick(0), TickDelta(12), ReplanMode::Replace)
        .unwrap();
    let cfg = bundle.grid.unwrap();
    let grid = ChunkedGridField::new_owned(cfg).unwrap();
    let mut flow = FlowField::new_owned(FlowConfig {
        chunk_size: cfg.chunk_size,
        chunks_x: cfg.chunks_x,
        chunks_y: cfg.chunks_y,
        floors: cfg.floors.try_into().unwrap(),
        origin_chunk_x: cfg.origin_chunk_x,
        origin_chunk_y: cfg.origin_chunk_y,
        max_goals: 2,
        max_portals: 2,
        layout_skew: cfg.layout_skew,
        tile_pool_pages: 16,
    })
    .unwrap();
    let mut view = AiReadView::default();
    view.cells
        .insert(agent, flow.local_to_cell(0, 0, 0).unwrap());
    flow.set_goal(flow.local_to_cell(0, 0, 1).unwrap()).unwrap();
    let graph = TacticalGraphField::new_owned(
        GraphConfig {
            layer_params: [None; MAX_LAYERS],
            layers: 1,
            update_policy: UpdatePolicy::EveryTick,
            diffusion: 1.,
            decay: 0.5,
        },
        &[TargetKey::Entity(1), TargetKey::Entity(2)],
        &[0, 1, 1],
        &[1],
        &[NormalizedScore::ONE],
    )
    .unwrap();
    rt.attach_spatial(SpatialAiWorld::new(
        grid,
        flow,
        graph,
        EqsPool::new_owned(4, 4).unwrap(),
    ))
    .unwrap();
    let unit = CrowdUnitId(42);
    let mut crowd = CrowdAiWorld::new(
        bundle.crowd.unwrap(),
        CrowdWorldConfig::new(1, 8, 8),
        1,
        0.25,
    )
    .unwrap();
    crowd
        .spawn_units(vec![(
            unit,
            CrowdGroup::Regiment(agent),
            CrowdArchetypeId(0),
            CrowdMotion {
                position: [1., 2.],
                velocity: [1., 0.],
            },
        )])
        .unwrap();
    rt.attach_crowd(crowd).unwrap();
    view.inputs
        .insert((agent, TargetKey::None, InputKey(1)), NormalizedScore::ONE);
    view.unit_inputs
        .insert((unit, InputKey(1)), NormalizedScore::ONE);
    let mut inputs = AiInputs::default();
    rt.step(Tick(0), &view, &mut inputs).unwrap();
    let snapshot = rt.step(Tick(1), &view, &mut inputs).unwrap();
    assert_eq!(
        snapshot.decision(Some(1), None).entries[0].1.action_id,
        Some(0)
    );
    assert_eq!(snapshot.spatial(Some(1), None).entries[0].1.flow, [1., 0.]);
    assert_eq!(snapshot.htn(Some(1), None).entries[0].1.task_id, Some(1));
    assert_eq!(
        snapshot.crowd(Some(42), None).entries[0].1.velocity,
        [1., 0.]
    );
}

// External authors can supply dynamic HTN targets not expressible in the RON schema.
fn dynamic_target_bundle(fallback: krisix::prelude::TargetKey) -> Vec<u8> {
    use krisix::prelude::*;
    let _fp = DeterministicFpGuard::enter();
    let mut brain = BrainBuilder::new(1, 1);
    let pool = brain.add_quota_pool("slots", 2, QuotaKeying::ByTargetSlot);
    let action = brain.add_action(
        "use",
        ActionDraft::new(ChannelId(0))
            .targeted(true)
            .quota(pool, TickDelta(2)),
    );
    let root = brain.add_scope("root", None, UnhandledCompletionPolicy::Stay);
    brain.scope_action(root, action);
    let brain = brain.build().unwrap();
    let mut domain = HtnDomainBuilder::new();
    let fact = domain.add_target_fact("destination", TargetKey::Slot(SlotId(2)));
    domain.add_primitive(
        "visit",
        PrimitiveDraft::new(ActionId(0))
            .target(fallback)
            .target_fact(fact),
    );
    let domain = domain.build().unwrap();
    let extras = BundleExtras::new()
        .with_symbols(false)
        .with_htn_domain(&domain);
    assert!(!krisix_cook::validate::diagnose_bundle(&brain, &extras).has_errors());
    let bytes = cook_bundle(&brain, extras).unwrap().into_bytes();
    let decoded = decode_bundle(&bytes, &WireLimits::default(), DecodeOptions::new()).unwrap();
    assert!(decoded.htn_domain.is_some());
    bytes
}

#[test]
fn external_htn_uses_dynamic_slot_fact_for_keyed_quota() {
    use krisix::prelude::{SlotId, TargetKey};
    let bytes = dynamic_target_bundle(TargetKey::Slot(SlotId(1)));
    validate_shipping(&bytes).unwrap();
    #[cfg(feature = "delivery")]
    crate::external_importer::response::admit_payload(
        nara_asset::AssetProductRef::primary(meta().id()),
        NpakEntryKind::AiBundle,
        &bytes,
        &[],
    )
    .unwrap();
    // The dynamic slot also supersedes an unused Entity fallback in both Cook and runtime loaders.
    let fallback_bytes = dynamic_target_bundle(TargetKey::Entity(5));
    validate_shipping(&fallback_bytes).unwrap();
    #[cfg(feature = "delivery")]
    crate::external_importer::response::admit_payload(
        nara_asset::AssetProductRef::primary(meta().id()),
        NpakEntryKind::AiBundle,
        &fallback_bytes,
        &[],
    )
    .unwrap();
}
