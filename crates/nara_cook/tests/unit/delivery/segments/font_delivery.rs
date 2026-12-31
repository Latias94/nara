use super::*;
use crate::font_subset::{FontRunSpec, cook_font_subsets};
use nara_asset_formats::font::FontFace;
use nara_core::MemoryCeilingProfile;

fn font_pack() -> (Pack, AssetProductRef, [AssetProductRef; 2]) {
    let face = FontFace::from_bytes(
        std::fs::read("../nara_ui/assets/FiraSans-Regular.ttf").unwrap(),
        0,
    )
    .unwrap();
    let shard = |text: &str| {
        let run = FontRunSpec {
            text: text.into(),
            ..Default::default()
        };
        let cook =
            cook_font_subsets(std::slice::from_ref(&face), &[run], Default::default()).unwrap();
        let font = cook.artifacts.into_values().next().unwrap();
        assert_eq!(face.id(), font.source_face_id);
        payload(NpakEntryKind::Font, vec![], &font.subset_bytes)
    };
    let font = key(2);
    let deferred = ["locale/fr", "chapter/2"]
        .map(|name| AssetProductRef::named(font.source_id(), name).unwrap());
    let mut eager = shard("Play");
    eager.deferred_dependencies = deferred.to_vec();
    let mut project = pack([
        (key(1), payload(NpakEntryKind::Raw, vec![font], b"start")),
        (font, eager),
        (deferred[0], shard("Étoile")),
        (deferred[1], shard("office")),
    ]);
    project.policy.isolated_fonts = deferred.into_iter().map(|key| (key, vec![])).collect();
    (project, font, deferred)
}

#[test]
fn cold_font_delivery_uses_only_requested_digest_urls_under_both_profiles() {
    let (project, font, deferred) = font_pack();
    let output = tempfile::tempdir().unwrap();
    let packs = export_web(
        &project,
        &[],
        &[key(1).source_id()],
        output.path(),
        &mut || false,
    )
    .unwrap();
    let mut report = packs.report(output.path());
    let manifest = AssetBuildManifest::decode(&fs::read(&report.manifest).unwrap()).unwrap();
    let ids = deferred.map(|key| manifest.index()[&key].segment);
    assert_ne!(ids[0], ids[1]);
    assert!(!ids.contains(&SegmentId::BOOT));
    assert!(manifest.boot().dependencies.is_empty());
    assert_eq!(manifest.index()[&font].segment, SegmentId::BOOT);
    for (profile, budget) in [
        (
            MemoryCeilingProfile::WasmStandard,
            SegmentBudgetConfig::wasm_standard(),
        ),
        (
            MemoryCeilingProfile::WasmConstrained,
            SegmentBudgetConfig::wasm_constrained(),
        ),
    ] {
        report.qualify_web(profile).unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let backend = SegmentedAssetBackend::new(
            manifest.clone(),
            StaticGet {
                root: output.path().to_owned(),
                requests: requests.clone(),
            },
            budget,
        );
        let cancel = SegmentCancellation::default();
        ready(backend.request_segment(SegmentId::BOOT, &cancel)).unwrap();
        assert_eq!(*requests.lock().unwrap(), [SegmentId::BOOT]);
        let read = |reference| {
            let bytes = backend
                .read_resident(reference, Some(NpakEntryKind::Font))
                .unwrap()
                .bytes;
            assert_eq!(bytes, project.products[&reference].bytes);
            FontFace::from_bytes(bytes, 0).unwrap()
        };
        assert!(read(font).charmap().map('É').is_none());
        for reference in deferred {
            assert!(matches!(
                backend.read_resident(reference, None),
                Err(AssetLoadError::NotResident { .. })
            ));
        }
        ready(backend.request_product(deferred[0], &cancel)).unwrap();
        assert!(read(deferred[0]).charmap().map('É').is_some());
        assert_eq!(*requests.lock().unwrap(), [SegmentId::BOOT, ids[0]]);
        assert!(matches!(
            backend.read_resident(deferred[1], None),
            Err(AssetLoadError::NotResident { .. })
        ));
        ready(backend.request_product(deferred[1], &cancel)).unwrap();
        assert!(read(deferred[1]).charmap().map('f').is_some());
        assert_eq!(*requests.lock().unwrap(), [SegmentId::BOOT, ids[0], ids[1]]);
    }
    report.policy.isolated_fonts.insert(font, vec![]);
    let leaked = report
        .qualify_web(MemoryCeilingProfile::WasmStandard)
        .unwrap_err();
    report.policy.isolated_fonts.remove(&font);
    assert!(
        matches!(leaked,DeliveryError::WebIntegrity(WebIntegrityError::EagerFont(k)) if k==font)
    );

    let descriptor = manifest.descriptor(ids[0]).unwrap();
    let url = descriptor.relative_url();
    let path = output.path().join(&url);
    let mut bytes = fs::read(&path).unwrap();
    assert_eq!(url, format!("packs/{}.npak", blake3::hash(&bytes).to_hex()));
    *bytes.last_mut().unwrap() ^= 1;
    fs::write(path, bytes).unwrap();
    let corrupt = report
        .qualify_web(MemoryCeilingProfile::WasmConstrained)
        .unwrap_err();
    assert!(
        matches!(corrupt,DeliveryError::WebIntegrity(WebIntegrityError::Digest(id)) if id==ids[0])
    );
    let backend = SegmentedAssetBackend::new(
        manifest,
        StaticGet {
            root: output.path().to_owned(),
            requests: Default::default(),
        },
        SegmentBudgetConfig::wasm_constrained(),
    );
    let cancel = SegmentCancellation::default();
    ready(backend.request_segment(SegmentId::BOOT, &cancel)).unwrap();
    assert!(matches!(
        ready(backend.request_segment(ids[0], &cancel)),
        Err(SegmentError::Digest)
    ));
    assert!(matches!(
        backend.read_resident(deferred[0], None),
        Err(AssetLoadError::NotResident { .. })
    ));
}

#[test]
fn web_rejects_deferred_font_reachable_through_an_eager_edge_before_publish() {
    let (mut project, _, deferred) = font_pack();
    project
        .products
        .get_mut(&key(1))
        .unwrap()
        .dependencies
        .push(deferred[0]);
    let output = tempfile::tempdir().unwrap();
    let error = export_web(
        &project,
        &[],
        &[key(1).source_id()],
        output.path(),
        &mut || false,
    )
    .err()
    .unwrap();
    assert!(
        matches!(error,DeliveryError::WebIntegrity(WebIntegrityError::EagerFont(k)) if k==deferred[0])
    );
    assert!(!output.path().join(ASSET_BUILD_MANIFEST).exists());
    assert_eq!(
        fs::read_dir(output.path().join("packs")).unwrap().count(),
        0
    );
}

#[test]
fn web_fonts_must_be_readable_without_a_woff_decoder() {
    let project = pack([(key(1), payload(NpakEntryKind::Font, vec![], b"wOF2"))]);
    let grouping = Grouping::boot(&project, &[], &[key(1).source_id()]);
    let error =
        validate_web_segments(&grouping, SegmentBudgetConfig::wasm_standard(), |_| 4).unwrap_err();
    assert!(matches!(error,DeliveryError::WebIntegrity(WebIntegrityError::Font(k)) if k==key(1)));
}

#[test]
fn both_web_tiers_reject_font_residency_and_boot_plus_chapter_overflow() {
    let (project, font, deferred) = font_pack();
    let groups = Grouping::boot(&project, &[], &[key(1).source_id()]).complete(&[]);
    for (budget, input, resident) in [
        (SegmentBudgetConfig::wasm_standard(), 96, 128),
        (SegmentBudgetConfig::wasm_constrained(), 48, 64),
    ] {
        assert_eq!(budget.input_decode_bytes, input << 20);
        assert_eq!(budget.resident_output_bytes, resident << 20);
        let input = budget.input_decode_bytes as u64;
        let chapter = groups.index[&deferred[1]];
        for (encoded, expected) in [
            (input + 1, WebSegmentLimit::Encoded),
            (input, WebSegmentLimit::Decode),
        ] {
            let peak = SegmentBudgetConfig::staged_input_bytes(encoded, 1);
            let error = web_budget::validate_input_costs(
                None,
                chapter,
                encoded,
                peak,
                budget,
                vec![(encoded, 0, deferred[1])],
            )
            .unwrap_err();
            let failure = error.web_segment_budget().unwrap();
            assert_eq!(failure.budget, expected);
            assert_eq!(failure.segment, chapter);
            assert_eq!(failure.limit, input);
        }
        let limit = budget.resident_output_bytes as u64;
        // Charge simulated decoded lengths through the production admission path.
        let error =
            validate_web_segments(&groups, budget, |key| if key == font { limit } else { 1 })
                .unwrap_err();
        let failure = error.web_segment_budget().unwrap();
        assert_eq!(failure.budget, WebSegmentLimit::Resident);
        assert_eq!(failure.segment, SegmentId::BOOT);
        assert_eq!(failure.limit, limit);
        let error = validate_web_segments(&groups, budget, |key| {
            if key == font || key == deferred[1] {
                limit / 2
            } else {
                1
            }
        })
        .unwrap_err();
        let failure = error.web_segment_budget().unwrap();
        assert_eq!(failure.budget, WebSegmentLimit::Closure);
        assert_eq!(failure.segment, groups.index[&deferred[1]]);
        assert!(failure.largest.contains(&font.to_string()));
        assert!(failure.largest.contains(&deferred[1].to_string()));
    }
}
#[path = "font_integrity.rs"]
mod integrity;
#[path = "font_project.rs"]
mod project;
