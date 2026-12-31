use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};

use nara::{
    app::App,
    asset::{
        AssetPlugin, AssetProductRef, RuntimeAssetBackend, SegmentBudgetConfig,
        SegmentCancellation, SegmentError, SegmentGet, SegmentHttpResponse, SegmentMemory,
        SegmentSink, SegmentTransport, SegmentedAssetBackend,
    },
    core::MemoryPressureLevel,
    render_data::{
        GlyphCacheKey, GlyphChannelMask, GlyphRasterLane, GlyphResidencyError, GlyphSubmissionId,
        layout_text_2d,
    },
    tasks::block_on,
};
use nara_asset::cooked::{AssetBuildManifest, NpakEntryKind, SegmentId};
use nara_cook::{
    DeliveryImporters,
    delivery::{FontDeliveryPlan, FontShardPlan, cook_project_with_importers, default_importers},
    font_subset::{FontRunSpec, cook_font_subsets, verify_subset_shaping_parity},
    process::ProjectTrust,
};

use super::*;

#[test]
fn late_adapter_budget_and_recovery_wait_for_active_glyph_leases() {
    let mut world = World::new();
    sync_budget(&mut world);
    let initial = world.resource::<GlyphResidencyCache>().clone();
    let mut adapter = nara::render_core::gpu::ResolvedRenderConfig::for_world(&world);
    adapter.memory = RenderMemoryBudget::wasm_standard();
    world.insert_resource(adapter);
    sync_budget(&mut world);
    let balanced = world.resource::<GlyphResidencyCache>().clone();
    assert!(!initial.same_store(&balanced));
    assert_eq!(world.resource::<GlyphBudget>().0, 6 << 20);
    let ticket = GlyphSubmissionId {
        epoch: 1,
        serial: 1,
    };
    let key = GlyphCacheKey::new([3; 32].into(), 1, GlyphRasterLane::BitmapFont, 7., 0).unwrap();
    let page = balanced
        .lock()
        .insert_dynamic_page(&[key], 4 << 20)
        .unwrap();
    balanced.pin_page_for_submission(page, ticket).unwrap();
    adapter.memory = RenderMemoryBudget::wasm_constrained();
    world.insert_resource(adapter);
    sync_budget(&mut world);
    assert!(
        world
            .resource::<GlyphResidencyCache>()
            .same_store(&balanced)
    );
    assert_eq!(balanced.metrics().pinned_bytes, 4 << 20);
    balanced.retire_submission(ticket);
    balanced.invalidate_for_device_recovery();
    sync_budget(&mut world);
    let compact = world.resource::<GlyphResidencyCache>().clone();
    assert!(!compact.same_store(&balanced));
    assert_eq!(
        compact.lock().insert_dynamic_page(&[key], 4 << 20),
        Err(GlyphResidencyError::Budget)
    );
    sync_budget(&mut world);
    assert!(world.resource::<GlyphResidencyCache>().same_store(&compact));
}

#[test]
fn gate_sign_uses_both_bitmap_pages_and_retires_in_flight_glyphs() {
    let mut app = App::new();
    app.add_plugin(AssetPlugin).unwrap();
    let world = app.world_mut().unwrap();
    let bytes = 10 * 7 * 4;
    let mut budget = RenderMemoryBudget::wasm_constrained();
    assert!(glyph_budget(budget) < glyph_budget(RenderMemoryBudget::wasm_standard()));
    assert!(
        glyph_budget(RenderMemoryBudget::wasm_standard())
            < glyph_budget(RenderMemoryBudget::default())
    );
    budget.sampled_image_budget_bytes = Some(32 * 2 * bytes);
    world.insert_resource(budget);
    install_world_text(world).unwrap();
    let sign = world.resource::<GateSign>();
    let atlas = world.resource::<Assets<FontAtlas2d>>().get(sign.0).unwrap();
    let layout = layout_text_2d(&sign.label(), atlas);
    assert_eq!(
        layout.glyphs.iter().map(|g| g.page).collect::<Vec<_>>(),
        [0, 0, 1, 1]
    );
    assert!(
        layout
            .glyphs
            .iter()
            .all(|g| g.channel_mask == GlyphChannelMask::ALPHA
                && g.lane == GlyphRasterLane::BitmapFont
                && g.sampler == SamplerDescriptor::NEAREST_CLAMP)
    );
    let cache = world.resource::<GlyphResidencyCache>();
    let mut store = cache.lock();
    let ticket = GlyphSubmissionId {
        epoch: 1,
        serial: 1,
    };
    let mut pages = Vec::new();
    for pair in layout.glyphs.as_chunks::<2>().0 {
        let image = world
            .resource::<Assets<ImageAsset>>()
            .get(pair[0].image)
            .unwrap();
        assert_eq!(image.pixels().len() as u64, bytes);
        assert_eq!(image.pixels()[3], 255);
        let instance = image.content_hash().as_bytes().into();
        let keys = pair
            .iter()
            .map(|g| GlyphCacheKey::new(instance, g.glyph_id, g.lane, atlas.px_size, 0).unwrap())
            .collect::<Vec<_>>();
        let page = store.insert_dynamic_page(&keys, bytes).unwrap();
        assert_eq!(store.lookup(&keys[1]), Some(page));
        pages.push((page, keys));
    }
    store.pin_page_for_submission(pages[0].0, ticket).unwrap();
    store.apply_memory_pressure(MemoryPressureLevel::Critical);
    assert!(store.lookup(&pages[1].1[0]).is_none());
    assert_eq!(store.metrics().pinned_bytes, bytes);
    assert_eq!(
        store.insert_dynamic_page(&pages[1].1, bytes),
        Err(GlyphResidencyError::Budget)
    );
    store.retire_submission(ticket);
    assert!(!store.validate(pages[0].0));
    assert_eq!(store.metrics().resident_bytes, 0);
    store.apply_memory_pressure(MemoryPressureLevel::Nominal);
    let restored = store.insert_dynamic_page(&pages[0].1, bytes).unwrap();
    assert_ne!(restored.generation, pages[0].0.generation);
    store.invalidate_for_device_recovery();
    assert!(!store.validate(restored));
}

struct LocalPacks {
    root: PathBuf,
    corrupt: Option<SegmentId>,
}

impl SegmentTransport for LocalPacks {
    fn get(
        &self,
        get: SegmentGet,
        sink: SegmentSink,
    ) -> Result<Box<dyn Send + Sync>, SegmentError> {
        let mut bytes = fs::read(self.root.join(get.relative_url)).unwrap();
        if self.corrupt == Some(get.segment) {
            bytes[0] ^= 1;
        }
        sink.response(SegmentHttpResponse::Full)?;
        for chunk in bytes.chunks(get.max_chunk_bytes) {
            sink.push(chunk)?;
        }
        sink.complete(Ok(()));
        Ok(Box::new(()))
    }
}

fn callsign(text: &str) -> Vec<FontRunSpec> {
    vec![FontRunSpec {
        text: text.into(),
        ..Default::default()
    }]
}

#[test]
fn callsign_fallback_shaping_rejects_a_broken_subset() {
    let faces = ["SC", "JP"].map(|locale| {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join(format!("assets/fonts/NotoSans{locale}-Callsign.otf"));
        FontFace::from_bytes(fs::read(path).unwrap(), 0).unwrap()
    });
    let runs = callsign("夜间中继ひらがな𠮷");
    let mut cook = cook_font_subsets(&faces, &runs, Default::default()).unwrap();
    assert_eq!(cook.artifacts.len(), 2);
    assert!(cook.runs[0].unrendered_clusters.is_empty());
    assert!(cook.runs[0].glyphs.iter().any(|g| g.face_index == 1));
    verify_subset_shaping_parity(&faces, &runs, &cook.runs, &cook.artifacts).unwrap();
    cook.artifacts
        .values_mut()
        .next()
        .unwrap()
        .glyph_remap
        .clear();
    assert!(verify_subset_shaping_parity(&faces, &runs, &cook.runs, &cook.artifacts).is_err());
}

#[cfg(all(feature = "source", feature = "schema"))]
fn font_project() -> tempfile::TempDir {
    let temp = stage_campaign().unwrap();
    // Exercise the same entry scenes with Japanese callsigns requested on demand.
    let manifest = temp.path().join("nara.toml");
    let text = fs::read_to_string(&manifest).unwrap();
    fs::write(
        manifest,
        text.replace("\"fonts/NotoSansJP-Callsign.otf\",", ""),
    )
    .unwrap();
    temp
}

#[cfg(not(all(feature = "source", feature = "schema")))]
fn font_project() -> tempfile::TempDir {
    let project = tempfile::tempdir().unwrap();
    let assets = project.path().join("assets");
    fs::create_dir_all(assets.join("fonts")).unwrap();
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("assets");
    for file in [
        "fonts/NotoSansSC-Callsign.otf",
        "fonts/NotoSansJP-Callsign.otf",
    ] {
        for name in [file.to_string(), format!("{file}.meta")] {
            fs::copy(source.join(&name), assets.join(name)).unwrap();
        }
    }
    // Isolate the font closure from gameplay component schemas and unrelated scene textures.
    fs::copy(
        source.join("night-relay.scene.ron.meta"),
        assets.join("night-relay.scene.ron.meta"),
    )
    .unwrap();
    fs::write(
        assets.join("night-relay.scene.ron"),
        r#"Scene(version: 1, id: "681a78dc-b6ab-4f3a-8eb6-4742d2ced237", entities: [])"#,
    )
    .unwrap();
    fs::write(
        project.path().join("nara.toml"),
        r#"[project]
name = "Night Relay"
version = "0.1.0"
[delivery]
scenes = ["night-relay.scene.ron"]
boot_assets = ["fonts/NotoSansSC-Callsign.otf"]
"#,
    )
    .unwrap();
    project
}

#[test]
fn callsign_shards_are_deferred_and_fit_both_web_budgets() {
    let project = font_project();
    let sc = NOTO_SANS_SC.parse().unwrap();
    let boot = AssetProductRef::primary(sc);
    let deferred = AssetProductRef::named(sc, "callsign/ja").unwrap();
    let plan = FontDeliveryPlan {
        fonts: BTreeMap::from([(
            sc,
            FontShardPlan {
                primary: callsign("夜间中继"),
                fallbacks: vec![(NOTO_SANS_JP.parse().unwrap(), 0)],
                deferred: BTreeMap::from([("callsign/ja".into(), callsign("ひらがなカタカナ𠮷"))]),
                ..Default::default()
            },
        )]),
        co_resident: vec![vec![boot, deferred]],
    };
    let importers = DeliveryImporters::from(default_importers().unwrap()).with_font_delivery(plan);
    let report = cook_project_with_importers(
        project.path(),
        ProjectTrust::Untrusted,
        importers,
        || false,
        |_| {},
    )
    .unwrap()
    .segmented
    .unwrap();
    let manifest = AssetBuildManifest::decode(&fs::read(&report.manifest).unwrap()).unwrap();
    let shard = manifest.index()[&deferred].segment;
    assert_ne!(shard, SegmentId::BOOT);
    assert_eq!(manifest.index()[&boot].segment, SegmentId::BOOT);
    assert_eq!(report.policy.co_resident, [vec![boot, deferred]]);
    assert!(
        !manifest
            .index()
            .contains_key(&AssetProductRef::primary(NOTO_SANS_JP.parse().unwrap()))
    );
    assert_eq!(
        report.policy.isolated_fonts[&deferred],
        [FontShardPlan::metadata_product(deferred)]
    );
    let open = |budget, corrupt| {
        SegmentedAssetBackend::new(
            manifest.clone(),
            LocalPacks {
                root: report.manifest.parent().unwrap().to_owned(),
                corrupt,
            },
            budget,
        )
    };
    let cancel = SegmentCancellation::default();
    for budget in [
        SegmentBudgetConfig::wasm_standard(),
        SegmentBudgetConfig::wasm_constrained(),
    ] {
        let loader = open(budget, None);
        block_on(loader.request_segment(SegmentId::BOOT, &cancel)).unwrap();
        assert!(
            loader
                .read_product_shared(deferred, None)
                .unwrap()
                .is_none()
        );
        let before = loader.budget_used(SegmentMemory::ResidentOutput);
        block_on(loader.request_product(deferred, &cancel)).unwrap();
        let after = loader.budget_used(SegmentMemory::ResidentOutput);
        assert!(before < after && after <= budget.resident_output_bytes);
        let faces = [boot, deferred].map(|product| {
            let bytes = loader
                .read_resident(product, Some(NpakEntryKind::Font))
                .unwrap()
                .bytes;
            let face = FontFace::from_bytes(bytes, 0).unwrap();
            assert!(
                loader
                    .read_resident(
                        FontShardPlan::metadata_product(product),
                        Some(NpakEntryKind::Raw)
                    )
                    .is_ok()
            );
            face
        });
        for (face, text) in faces.iter().zip(["夜间中继", "ひらがなカタカナ𠮷"]) {
            super::tests::assert_callsign_glyphs(&faces, text, face.bytes.as_slice());
        }
    }
    let budget = SegmentBudgetConfig::wasm_constrained();
    let corrupt = open(budget, Some(shard));
    assert_eq!(
        block_on(corrupt.request_segment(shard, &cancel)),
        Err(SegmentError::Digest)
    );
    let tight = open(
        SegmentBudgetConfig {
            input_decode_bytes: 1,
            ..budget
        },
        None,
    );
    assert!(matches!(
        block_on(tight.request_segment(shard, &cancel)),
        Err(SegmentError::Budget { .. })
    ));
}

#[cfg(all(feature = "source", feature = "schema"))]
#[test]
fn shipped_campaign_boot_loads_both_primary_faces_under_each_web_budget() {
    let project = stage_campaign().unwrap();
    assert_eq!(
        fs::read(project.path().join("nara.toml")).unwrap(),
        include_bytes!("../../../nara.toml")
    );
    let report = cook_project_with_importers(
        project.path(),
        ProjectTrust::Untrusted,
        DeliveryImporters::from(default_importers().unwrap()),
        || false,
        |_| {},
    )
    .unwrap()
    .segmented
    .unwrap();
    let manifest = AssetBuildManifest::decode(&fs::read(&report.manifest).unwrap()).unwrap();
    let fonts =
        [NOTO_SANS_SC, NOTO_SANS_JP].map(|id| AssetProductRef::primary(id.parse().unwrap()));
    let entry = AssetProductRef::primary(crate::campaign::Sector::One.asset().unwrap());
    for product in [entry, fonts[0], fonts[1]] {
        assert_eq!(manifest.index()[&product].segment, SegmentId::BOOT);
    }
    for budget in [
        SegmentBudgetConfig::wasm_standard(),
        SegmentBudgetConfig::wasm_constrained(),
    ] {
        let loader = SegmentedAssetBackend::new(
            manifest.clone(),
            LocalPacks {
                root: report.manifest.parent().unwrap().to_owned(),
                corrupt: None,
            },
            budget,
        );
        block_on(loader.request_segment(SegmentId::BOOT, &SegmentCancellation::default())).unwrap();
        for (product, record) in manifest.index() {
            if record.segment == SegmentId::BOOT {
                assert!(
                    loader
                        .read_product_shared(*product, None)
                        .unwrap()
                        .is_some()
                );
            }
        }
        let bytes = loader.budget_used(SegmentMemory::ResidentOutput);
        assert!(bytes > 0 && bytes <= budget.resident_output_bytes);
        let faces = fonts.map(|font| {
            let bytes = loader
                .read_resident(font, Some(NpakEntryKind::Font))
                .unwrap()
                .bytes;
            FontFace::from_bytes(bytes, 0).unwrap()
        });
        for (face, text) in faces.iter().zip(["夜间中继", "ひらがなカタカナ𠮷"]) {
            super::tests::assert_callsign_glyphs(&faces, text, face.bytes.as_slice());
        }
    }
}

#[cfg(all(feature = "source", feature = "schema"))]
fn stage_campaign() -> Result<tempfile::TempDir, Box<dyn Error>> {
    let temp = crate::headless::delivery::stage_project()?;
    let mut app = App::new();
    app.add_plugins(nara::prelude::MinimalPlugins)?;
    crate::register_game_schema(&mut app)?;
    let path = temp.path().join(nara_cook::schema::SCHEMA_CACHE_PATH);
    fs::create_dir_all(path.parent().unwrap())?;
    fs::write(path, nara::reflect::schema_json(&app)?)?;
    Ok(temp)
}
