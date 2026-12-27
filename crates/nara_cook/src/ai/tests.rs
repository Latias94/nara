use super::*;
use krisix::prelude::{KRISIXBN_MAGIC, SectionFlags, SectionWriter};
use nara_asset::{AssetMeta, ImportContext, cook::ImportCache};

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
fn registered_importer_and_cache_isolate_development_symbols() {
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
        assert_eq!(
            r.importer_for_path(&nara_asset::AssetSourcePath::new("assets/guard.ai.ron").unwrap()),
            Some(AI_IMPORTER)
        );
        let (bundle, cached) = cache
            .get_or_import_bundle(&r, SOURCE.as_bytes(), &ctx)
            .unwrap();
        assert_eq!(hit, cached);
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
