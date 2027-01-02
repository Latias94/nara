use nara_asset::{
    AssetLoadError, AssetProductRef, NpakEntryKind, RuntimeAssetBackend, SegmentCancellation,
    SegmentError, SegmentGet, SegmentHttpResponse, SegmentSink, SegmentTransport,
    SegmentedAssetBackend,
    cooked::{AssetBuildManifest, SegmentBudgetConfig, SegmentId},
};
use nara_asset_formats::font::FontFace;
use nara_cook::{delivery::DeliveryError, font_subset::FontRunSpec};
use nara_core::MemoryCeilingProfile;
use std::{
    collections::BTreeMap,
    fs,
    sync::{Arc, Mutex},
};
include!("../../fixtures/segment_transport.rs");
include!("../../fixtures/segment_key.rs");
use nara_cook::{
    DeliveryImporters,
    delivery::{FontDeliveryPlan, FontShardPlan, cook_project_with_importers, default_importers},
    process::ProjectTrust,
};

#[test]
fn project_cook_ships_verified_subsets_and_fetches_only_requested_shard() {
    let tmp = tempfile::tempdir().unwrap();
    let project = tmp.path();
    let assets = project.join("assets");
    fs::create_dir(&assets).unwrap();
    let scene = key(1).source_id();
    let font = key(2);
    let id = font.source_id();
    let fallback = key(3).source_id();
    fs::write(project.join("nara.toml"),"[project]\nname='Fixture'\nversion='0.1.0'\n[delivery]\nscenes=['first.scene.ron']\nboot_assets=['ui.ttf']\n").unwrap();
    fs::write(
        assets.join("first.scene.ron"),
        format!(r#"Scene(version: 1, id: "{scene}", entities: [])"#),
    )
    .unwrap();
    let original = fs::read("../nara_ui/assets/FiraSans-Regular.ttf").unwrap();
    fs::write(assets.join("ui.ttf"), &original).unwrap();
    fs::write(
        assets.join("cjk.otf"),
        include_bytes!("../../fixtures/NotoSansSC-Callsign.otf"),
    )
    .unwrap();
    for (name, asset, importer) in [
        ("first.scene.ron", scene, "nara.scene"),
        ("ui.ttf", id, nara_asset::FONT_IMPORTER),
        ("cjk.otf", fallback, nara_asset::FONT_IMPORTER),
    ] {
        fs::write(
            assets.join(format!("{name}.meta")),
            format!(r#"AssetMeta(id: "{asset}", importer: "{importer}", settings: ())"#),
        )
        .unwrap();
    }
    let runs = |text: &str| {
        vec![FontRunSpec {
            text: text.into(),
            ..Default::default()
        }]
    };
    let [fr, chapter] =
        ["locale/fr", "chapter/2"].map(|name| AssetProductRef::named(id, name).unwrap());
    let cook = |locale: &str| {
        let shards = FontShardPlan {
            fallbacks: vec![(fallback, 0)],
            primary: runs("Play"),
            deferred: BTreeMap::from([
                ("locale/fr".into(), runs(locale)),
                ("chapter/2".into(), runs("office航")),
            ]),
            ..Default::default()
        };
        let plan = FontDeliveryPlan {
            fonts: BTreeMap::from([(id, shards)]),
            co_resident: vec![vec![font, fr, chapter]],
        };
        let importers =
            DeliveryImporters::from(default_importers().unwrap()).with_font_delivery(plan);
        cook_project_with_importers(
            project,
            ProjectTrust::Untrusted,
            importers,
            || false,
            |_| {},
        )
    };
    let report = cook("Étoile").unwrap().segmented.unwrap();
    let manifest_bytes = fs::read(&report.manifest).unwrap();
    let manifest = AssetBuildManifest::decode(&manifest_bytes).unwrap();
    assert_eq!(report.policy.isolated_fonts[&chapter].len(), 2);
    assert_eq!(report.policy.co_resident, [vec![font, fr, chapter]]);
    for tier in [
        MemoryCeilingProfile::WasmConstrained,
        MemoryCeilingProfile::WasmStandard,
    ] {
        report.qualify_web(tier).unwrap();
    }
    assert!(
        !manifest
            .index()
            .contains_key(&AssetProductRef::primary(fallback))
    );
    let requests = Arc::new(Mutex::new(Vec::new()));
    let backend = SegmentedAssetBackend::new(
        manifest.clone(),
        StaticGet {
            root: report.manifest.parent().unwrap().into(),
            requests: requests.clone(),
        },
        SegmentBudgetConfig::wasm_constrained(),
    );
    let cancel = SegmentCancellation::default();
    ready(backend.request_segment(SegmentId::BOOT, &cancel)).unwrap();
    let read = |root| {
        let bytes = backend
            .read_resident(root, Some(NpakEntryKind::Font))
            .unwrap()
            .bytes;
        assert!(bytes.len() < original.len());
        let metadata = backend
            .read_resident(
                FontShardPlan::metadata_product(root),
                Some(NpakEntryKind::Raw),
            )
            .unwrap()
            .bytes;
        let metadata: serde_json::Value = serde_json::from_slice(&metadata).unwrap();
        let instances = metadata["instances"].as_array().unwrap();
        assert_eq!(instances.len(), if root == chapter { 2 } else { 1 });
        let instance = &instances[0];
        assert_eq!(instance["product"], serde_json::json!(root.to_bytes()));
        assert_eq!(
            instance["subset_digest"],
            serde_json::json!(blake3::hash(&bytes).as_bytes())
        );
        assert_eq!(instance["glyph_remap"]["0"], 0);
        assert_eq!(instance["instance_id"].as_array().unwrap().len(), 32);
        FontFace::from_bytes(bytes, 0).unwrap()
    };
    assert!(read(font).charmap().map('É').is_none());
    assert_eq!(*requests.lock().unwrap(), [SegmentId::BOOT]);
    assert!(matches!(
        backend.read_resident(fr, None),
        Err(AssetLoadError::NotResident { .. })
    ));
    ready(backend.request_product(fr, &cancel)).unwrap();
    assert!(read(fr).charmap().map('É').is_some());
    assert!(matches!(
        backend.read_resident(chapter, None),
        Err(AssetLoadError::NotResident { .. })
    ));
    ready(backend.request_product(chapter, &cancel)).unwrap();
    assert!(read(chapter).charmap().map('f').is_some());
    assert_eq!(
        *requests.lock().unwrap(),
        [
            SegmentId::BOOT,
            manifest.index()[&fr].segment,
            manifest.index()[&chapter].segment
        ]
    );
    // An import cache hit must still qualify the new corpus before publication.
    let failure = cook("\u{10ffff}").err().unwrap();
    assert!(
        matches!(
            failure,
            DeliveryError::FontDelivery(nara_cook::delivery::FontDeliveryError::Subset {
                source: nara_cook::font_subset::FontSubsetError::UnrenderedCluster { .. },
                ..
            })
        ),
        "{failure:?}"
    );
    assert_eq!(fs::read(&report.manifest).unwrap(), manifest_bytes);
}
