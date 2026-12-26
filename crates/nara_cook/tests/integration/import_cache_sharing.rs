use std::{
    collections::BTreeSet,
    fs::{self, File},
    hint::black_box,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant, SystemTime},
};

use nara_app::App;
use nara_asset::{
    AssetAppExt, AssetImporter, AssetPlugin, AssetProductRef, AssetStates, Assets, ImportContext,
    ImportError, ImportedBundle, ImporterRegistry, LoadState, NpakEntryKind,
    ProjectReloadValidation, RuntimeAssetMode, RuntimeAssetPayload, RuntimeAssetSource,
    cook::host_import_target,
    image::{ImageAsset, ImageFormat},
    load_asset_sync,
    watch::ProjectImportWatchPlugin,
};
use nara_cook::{
    delivery::{
        CookOptions, DeliveryError, DeliveryReport, SharedDdcConfig, cook_project,
        cook_project_with_cache_stats, default_importers,
    },
    process::ProjectTrust,
};
use nara_core::ProjectWorkspaceLayout;
use nara_ecs::Resource;
use nara_render_frame::shader::{PostProcessShaderAsset, PostProcessShaderLoader};

const PILOT: &str = "0193f300-657f-7000-8000-000000000001";
const PNG: &str = "0193a100-1111-7000-8000-000000000001";
const SHADER: &str = "0193a100-1111-7000-8000-000000000002";
const MODULE: &str = "0193a100-1111-7000-8000-000000000003";
const SNAPSHOT: &str = "0193a100-1111-7000-8000-000000000004";
const EFFECT: &str = r#"import package::tuning::gain;
@group(0) @binding(0) var scene: texture_2d<f32>;
@group(0) @binding(1) var linear_sampler: sampler;
@fragment fn fs_main(@builtin(position) position: vec4f) -> @location(0) vec4f {
    let uv = position.xy / vec2f(textureDimensions(scene));
    let color = textureSample(scene, linear_sampler, uv);
    return vec4f(color.rgb * gain(), color.a);
}
"#;

fn fixture() -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    let assets = root.path().join("assets");
    fs::create_dir(&assets).unwrap();
    fs::write(root.path().join("nara.toml"), format!(
        "[project]\nname = 'Cache sharing fixture'\nversion = '0.1.0'\n[delivery]\nassets = ['{PILOT}', '{PNG}', '{SHADER}']\n"
    )).unwrap();
    fs::write(
        assets.join("relay-robot.glb"),
        include_bytes!("../fixtures/baozi_extended/RiggedSimple/RiggedSimple.glb"),
    )
    .unwrap();
    fs::write(
        assets.join("relay-robot.glb.meta"),
        format!(r#"AssetMeta(id: "{PILOT}", importer: "nara.baozi", settings: ())"#),
    )
    .unwrap();
    fs::write(
        assets.join("power-cell.png"),
        include_bytes!("../fixtures/power-cell.png"),
    )
    .unwrap();
    fs::write(assets.join("effect.post.wesl"), EFFECT).unwrap();
    fs::write(
        assets.join("tuning.wesl"),
        "fn gain() -> f32 { return 0.25; }",
    )
    .unwrap();
    for (path, id, importer, settings) in [
        (
            "power-cell.png",
            PNG,
            "nara.image",
            "(mipmaps: true, compression: Bc7)",
        ),
        ("effect.post.wesl", SHADER, "nara.post-process-shader", "()"),
        ("tuning.wesl", MODULE, nara_asset::SHADER_LIB_IMPORTER, "()"),
    ] {
        fs::write(
            assets.join(format!("{path}.meta")),
            format!(r#"AssetMeta(id: "{id}", importer: "{importer}", settings: {settings})"#),
        )
        .unwrap();
    }
    root
}

struct CountedImporter {
    stock: ImporterRegistry,
    id: &'static str,
    calls: Arc<AtomicUsize>,
}

impl CountedImporter {
    fn adapter(&self) -> &dyn AssetImporter {
        self.stock.get(self.id).unwrap()
    }
}

impl AssetImporter for CountedImporter {
    fn id(&self) -> &str {
        self.id
    }
    fn version(&self) -> &str {
        self.adapter().version()
    }
    fn extensions(&self) -> &[&str] {
        self.adapter().extensions()
    }
    fn uses_source_path(&self) -> bool {
        self.adapter().uses_source_path()
    }
    fn source_limit(&self) -> usize {
        self.adapter().source_limit()
    }
    fn import(
        &self,
        bytes: &[u8],
        context: &ImportContext<'_>,
    ) -> Result<ImportedBundle, ImportError> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        self.adapter().import(bytes, context)
    }
}

fn counted_importers() -> (ImporterRegistry, Arc<AtomicUsize>) {
    let stock = default_importers().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let mut importers = ImporterRegistry::new();
    for id in [
        nara_import_baozi::IMPORTER_ID,
        "nara.image",
        "nara.post-process-shader",
    ] {
        importers
            .register(CountedImporter {
                stock: stock.clone(),
                id,
                calls: calls.clone(),
            })
            .unwrap();
    }
    (importers, calls)
}

fn cached_mount(root: &Path, importers: ImporterRegistry) -> RuntimeAssetSource {
    RuntimeAssetSource::from_project_dir_with_importers_and_cache(root, "assets", importers)
        .unwrap()
}

fn read_products(source: &RuntimeAssetSource) -> Vec<(NpakEntryKind, RuntimeAssetPayload)> {
    let backend = source.backend();
    let mut pending =
        Vec::from([PILOT, PNG, SHADER].map(|id| AssetProductRef::primary(id.parse().unwrap())));
    let mut visited = BTreeSet::new();
    let mut products = Vec::new();
    while let Some(reference) = pending.pop() {
        if visited.insert(reference) {
            let kind = backend.product_kind(reference).unwrap().unwrap();
            let payload = backend.read_product(reference, Some(kind)).unwrap();
            assert_eq!(payload.mode, RuntimeAssetMode::Cooked);
            pending.extend_from_slice(&payload.dependencies);
            products.push((kind, payload));
        }
    }
    products
}

fn cook(root: &Path) -> DeliveryReport {
    cook_project(root, ProjectTrust::Untrusted, || false, |_| {}).unwrap()
}

fn expired_bundle(root: &Path) -> std::path::PathBuf {
    let directory = ProjectWorkspaceLayout::new(root).import_cache_dir();
    fs::create_dir_all(&directory).unwrap();
    let path = directory.join(format!("bundle-{}.bin", "e".repeat(64)));
    File::create(&path)
        .unwrap()
        .set_modified(SystemTime::now() - Duration::from_hours(31 * 24))
        .unwrap();
    path
}

fn wait_until_pruned(expired: &Path) {
    let mut delay = Duration::from_millis(1);
    let deadline = Instant::now() + Duration::from_secs(10);
    while expired.is_file() {
        assert!(
            Instant::now() < deadline,
            "preview never swept after the import burst"
        );
        thread::park_timeout(delay.min(deadline.saturating_duration_since(Instant::now())));
        delay = Duration::from_millis(2);
    }
}

#[test]
fn cook_and_preview_cross_warm_the_host_cache_in_both_directions() {
    let cook_first = fixture();
    let expired = expired_bundle(cook_first.path());
    let report = cook(cook_first.path());
    assert_eq!((report.cache_hits, report.cache_misses), (0, 3));
    assert!(!expired.exists());
    let (importers, calls) = counted_importers();
    let warm = cached_mount(cook_first.path(), importers.clone());
    let products = read_products(&warm);
    assert_eq!(calls.load(Ordering::Relaxed), 0);
    assert!(
        products
            .iter()
            .any(|(kind, _)| *kind == NpakEntryKind::Skeleton)
    );
    assert!(
        products
            .iter()
            .any(|(kind, payload)| *kind == NpakEntryKind::Image && {
                let image = ImageAsset::from_cooked(&payload.bytes).unwrap();
                image.format() == ImageFormat::Bc7 && image.mips().len() > 1
            })
    );

    let preview_first = fixture();
    let expired = expired_bundle(preview_first.path());
    let preview = cached_mount(preview_first.path(), importers);
    let preview_products = read_products(&preview);
    assert_eq!(calls.load(Ordering::Relaxed), 3);
    wait_until_pruned(&expired);
    drop(preview);
    assert!(!expired.exists());
    assert_eq!(preview_products.len(), products.len());
    for ((kind, payload), (preview_kind, preview_payload)) in products.iter().zip(preview_products)
    {
        assert_eq!(*kind, preview_kind);
        assert_eq!(payload.bytes, preview_payload.bytes);
    }
    let report = cook(preview_first.path());
    assert_eq!((report.cache_hits, report.cache_misses), (3, 0));
}

#[test]
fn preview_sweeps_after_later_publications_in_the_same_burst() {
    let fixture = fixture();
    let root = fixture.path();
    let preview = cached_mount(root, default_importers().unwrap());
    preview
        .backend()
        .read_product(
            AssetProductRef::primary(PNG.parse().unwrap()),
            Some(NpakEntryKind::Image),
        )
        .unwrap();
    let expired = expired_bundle(root);
    black_box(read_products(&preview));
    wait_until_pruned(&expired);
}

#[test]
fn cook_keeps_products_when_cache_publication_is_unavailable() {
    let fixture = fixture();
    let root = fixture.path();
    let cold = cook(root);
    let expected = fs::read(&cold.archive).unwrap();
    let directory = ProjectWorkspaceLayout::new(root).import_cache_dir();
    let mut obstructed = 0;
    for entry in fs::read_dir(&directory).unwrap() {
        let entry = entry.unwrap();
        if entry.file_name().to_string_lossy().starts_with("bundle-") {
            fs::remove_file(entry.path()).unwrap();
            fs::create_dir(entry.path()).unwrap();
            obstructed += 1;
        }
    }
    assert_eq!(obstructed, 3);
    let report = cook(root);
    assert_eq!((report.cache_hits, report.cache_misses), (0, 3));
    assert_eq!(fs::read(&report.archive).unwrap(), expected);
    assert_eq!(fs::read_dir(&directory).unwrap().count(), 4);

    fs::remove_file(&report.archive).unwrap();
    fs::create_dir(&report.archive).unwrap();
    assert!(matches!(
        cook_project(root, ProjectTrust::Untrusted, || false, |_| {}),
        Err(DeliveryError::Io(_))
    ));
}

#[test]
fn warm_cache_overlays_keep_observing_wesl_companion_edits() {
    #[derive(Default, Resource)]
    struct ReloadBatches(usize);

    let fixture = fixture();
    cook(fixture.path());
    let (importers, calls) = counted_importers();
    let source = cached_mount(fixture.path(), importers).with_product_overrides(
        [(
            AssetProductRef::primary(SNAPSHOT.parse().unwrap()),
            NpakEntryKind::Scene,
            b"snapshot".to_vec(),
        )],
        None,
    );
    let mut app = App::new();
    app.add_plugin(AssetPlugin).unwrap();
    app.set_asset_source(source).unwrap();
    app.register_asset_loader(PostProcessShaderLoader).unwrap();
    app.add_plugin(ProjectImportWatchPlugin).unwrap();
    app.init_resource::<ReloadBatches>().unwrap();
    app.insert_resource(ProjectReloadValidation::new(
        |_| Vec::new(),
        |world, _| {
            world.resource_mut::<ReloadBatches>().0 += 1;
            Ok(None)
        },
    ))
    .unwrap();
    let shader = load_asset_sync::<PostProcessShaderAsset>(
        app.world_mut().unwrap(),
        SHADER.parse().unwrap(),
    )
    .unwrap();
    let contains = |app: &App, text| {
        app.world()
            .resource::<Assets<PostProcessShaderAsset>>()
            .get(shader)
            .unwrap()
            .wgsl()
            .contains(text)
    };
    assert!(contains(&app, "0.25"));
    assert_eq!(calls.load(Ordering::Relaxed), 0);

    let assets = fixture.path().join("assets");
    let sidecar = fs::read_to_string(assets.join("tuning.wesl.meta")).unwrap();
    for (index, (path, source, expected)) in [
        ("tuning.wesl.meta", format!("{sidecar}\n"), "0.25"),
        (
            "tuning.wesl",
            "fn gain() -> f32 { return 0.75; }".into(),
            "0.75",
        ),
        (
            "effect.post.wesl",
            EFFECT.replace("gain(),", "gain() * 0.125,"),
            "0.125",
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let batches = app.world().resource::<ReloadBatches>().0;
        fs::write(assets.join(path), source).unwrap();
        super::update_until(
            &mut app,
            None,
            Duration::from_secs(5),
            &format!("{path} did not reload"),
            |app| {
                // A sidecar edit can revalidate the resident shader without changing its WGSL.
                app.world().resource::<ReloadBatches>().0 > batches && contains(app, expected)
            },
        );
        assert_eq!(calls.load(Ordering::Relaxed), index + 1);
    }

    let sibling = assets.join("tuning.wgsl");
    let sidecar = assets.join("tuning.wgsl.meta");
    fs::write(&sibling, "fn gain() -> f32 { return 0.5; }").unwrap();
    fs::write(&sidecar, r#"AssetMeta(id: "0193a100-1111-7000-8000-000000000005", importer: "nara.shader-lib", settings: ())"#).unwrap();
    let load_state = |app: &App| {
        app.world()
            .resource::<AssetStates>()
            .state(shader.id())
            .unwrap()
            .load_state()
            .clone()
    };
    super::update_until(
        &mut app,
        None,
        Duration::from_secs(5),
        "new companion did not invalidate the warm import",
        |app| {
            let LoadState::Failed { message } = load_state(app) else {
                return false;
            };
            assert!(
                message.contains("ambiguous module 'tuning': matches tuning.wesl, tuning.wgsl"),
                "{message}"
            );
            true
        },
    );
    assert!(contains(&app, "0.125"));

    fs::remove_file(sidecar).unwrap();
    fs::remove_file(sibling).unwrap();
    super::update_until(
        &mut app,
        None,
        Duration::from_secs(5),
        "removed companion did not restore the import",
        |app| load_state(app) == LoadState::Loaded,
    );
    assert!(contains(&app, "0.125"));
}

#[test]
#[ignore = "wall-clock benchmark for the preview cache gate"]
fn nic1_preview_cache_timings() {
    const SAMPLES: usize = 9;
    const REPEATS: u32 = 32;
    let mut cold = Vec::new();
    let mut warm = Vec::new();
    let mut repeat = Vec::new();
    let mut baseline = Vec::new();
    let timed_reads = |source: &RuntimeAssetSource| {
        let start = Instant::now();
        for _ in 0..REPEATS {
            black_box(read_products(source));
        }
        start.elapsed() / REPEATS
    };
    for sample in 0..SAMPLES {
        let fixture = fixture();
        let root = fixture.path();
        let (importers, calls) = counted_importers();
        assert!(
            !ProjectWorkspaceLayout::new(root)
                .import_cache_dir()
                .exists()
        );
        let start = Instant::now();
        let first = cached_mount(root, importers.clone());
        let products = black_box(read_products(&first));
        cold.push(start.elapsed());
        assert_eq!(calls.swap(0, Ordering::Relaxed), 3);
        drop(first);

        let start = Instant::now();
        let reopened = cached_mount(root, importers.clone());
        assert_eq!(black_box(read_products(&reopened)).len(), products.len());
        warm.push(start.elapsed());
        assert_eq!(calls.load(Ordering::Relaxed), 0);

        let memory = RuntimeAssetSource::from_project_dir_with_importers(
            root,
            "assets",
            importers,
            host_import_target(),
        )
        .unwrap();
        black_box(read_products(&memory));
        assert_eq!(calls.swap(0, Ordering::Relaxed), 3);
        let (disk_repeat, memory_repeat) = if sample % 2 == 0 {
            (timed_reads(&reopened), timed_reads(&memory))
        } else {
            let memory_repeat = timed_reads(&memory);
            (timed_reads(&reopened), memory_repeat)
        };
        assert_eq!(calls.load(Ordering::Relaxed), 0);
        repeat.push(disk_repeat);
        baseline.push(memory_repeat);
    }
    let median = |label, samples: &mut [Duration]| {
        samples.sort_unstable();
        let median = samples[samples.len() / 2];
        println!(
            "{label} {:.6} ms (range {:.6}–{:.6} ms)",
            median.as_secs_f64() * 1000.0,
            samples[0].as_secs_f64() * 1000.0,
            samples[samples.len() - 1].as_secs_f64() * 1000.0
        );
        median
    };
    let cold = median("Cold-empty", &mut cold);
    let warm = median("Warm-disk restart", &mut warm);
    let repeat = median("In-process repeat", &mut repeat);
    let baseline = median("Memory-only repeat", &mut baseline);
    assert!(
        warm * 2 < cold,
        "a fresh disk mount must be at least twice as fast"
    );
    assert!(
        repeat <= baseline.mul_f64(1.1),
        "RAM repeat is slower than the memory-only baseline beyond the noise budget"
    );
}

#[test]
fn cook_with_shared_ddc_hits_across_projects_promotes_to_l1_and_respects_modes_and_bypass() {
    let shared_root = tempfile::tempdir().unwrap();
    let ddc_dir = shared_root.path().join("ddc/nic1");
    let ddc_rw = SharedDdcConfig::read_write(ddc_dir.clone());
    let ddc_ro = SharedDdcConfig::read_only(ddc_dir.clone());
    let ddc_off = SharedDdcConfig::off(ddc_dir.clone());

    let project_a = fixture();
    let project_b = fixture();
    let project_c = fixture();

    // Project A cooks cold with RW L2 -> 3 misses, populates L1 and L2.
    let (importers_a, calls_a) = counted_importers();
    let (report_a, stats_a) = cook_project_with_cache_stats(
        project_a.path(),
        ProjectTrust::Untrusted,
        CookOptions::default().with_shared_ddc(ddc_rw.clone()),
        importers_a,
        || false,
        |_| {},
    )
    .unwrap();
    assert_eq!((report_a.cache_hits, report_a.cache_misses), (0, 3));
    assert_eq!(calls_a.load(Ordering::Relaxed), 3);
    assert_eq!(
        (
            stats_a.l1_hits,
            stats_a.l2_hits,
            stats_a.misses,
            stats_a.l2_writes
        ),
        (0, 0, 3, 3)
    );

    // Project B (empty L1) cooks with RO L2 -> hits L2 for all 3 without running importers,
    // promotes all 3 into Project B's L1, and never writes back to L2.
    let (importers_b, calls_b) = counted_importers();
    let (report_b, stats_b) = cook_project_with_cache_stats(
        project_b.path(),
        ProjectTrust::Untrusted,
        CookOptions::default().with_shared_ddc(ddc_ro),
        importers_b.clone(),
        || false,
        |_| {},
    )
    .unwrap();
    assert_eq!((report_b.cache_hits, report_b.cache_misses), (3, 0));
    assert_eq!(calls_b.load(Ordering::Relaxed), 0);
    assert_eq!(
        (
            stats_b.l1_hits,
            stats_b.l2_hits,
            stats_b.l2_promotions,
            stats_b.l2_writes
        ),
        (0, 3, 3, 0)
    );
    assert_eq!(
        fs::read(&report_b.archive).unwrap(),
        fs::read(&report_a.archive).unwrap()
    );

    // Project B's second cook hits its own promoted L1 directly (even after removing L2).
    let (report_b2, stats_b2) = cook_project_with_cache_stats(
        project_b.path(),
        ProjectTrust::Untrusted,
        CookOptions::default().with_shared_ddc(ddc_rw.clone()),
        importers_b.clone(),
        || false,
        |_| {},
    )
    .unwrap();
    assert_eq!((report_b2.cache_hits, report_b2.cache_misses), (3, 0));
    assert_eq!((stats_b2.l1_hits, stats_b2.l2_hits), (3, 0));

    // Bypassing cache skips both L1 and L2 and re-runs all 3 importers.
    let (report_bypass, stats_bypass) = cook_project_with_cache_stats(
        project_b.path(),
        ProjectTrust::Untrusted,
        CookOptions::default()
            .with_shared_ddc(ddc_rw)
            .with_bypass_cache(true),
        importers_b,
        || false,
        |_| {},
    )
    .unwrap();
    assert_eq!(
        (report_bypass.cache_hits, report_bypass.cache_misses),
        (0, 3)
    );
    assert_eq!(calls_b.load(Ordering::Relaxed), 3);
    assert_eq!(stats_bypass.total_hits(), 0);

    // Project C with SharedDdcMode::Off ignores the warm L2 completely.
    let (importers_c, calls_c) = counted_importers();
    let (report_c, stats_c) = cook_project_with_cache_stats(
        project_c.path(),
        ProjectTrust::Untrusted,
        CookOptions::default().with_shared_ddc(ddc_off),
        importers_c,
        || false,
        |_| {},
    )
    .unwrap();
    assert_eq!((report_c.cache_hits, report_c.cache_misses), (0, 3));
    assert_eq!(calls_c.load(Ordering::Relaxed), 3);
    assert_eq!(
        (stats_c.l1_hits, stats_c.l2_hits, stats_c.l2_writes),
        (0, 0, 0)
    );
}

#[test]
fn pure_l2_hit_cook_triggers_l1_prune_after_promotion() {
    let shared_root = tempfile::tempdir().unwrap();
    let ddc_dir = shared_root.path().join("ddc/nic1");
    let ddc_rw = SharedDdcConfig::read_write(ddc_dir.clone());
    let ddc_ro = SharedDdcConfig::read_only(ddc_dir);

    let project_a = fixture();
    let project_b = fixture();

    // Warm L2 from Project A.
    let (importers_a, _) = counted_importers();
    let (_, stats_a) = cook_project_with_cache_stats(
        project_a.path(),
        ProjectTrust::Untrusted,
        CookOptions::default().with_shared_ddc(ddc_rw),
        importers_a,
        || false,
        |_| {},
    )
    .unwrap();
    assert_eq!(stats_a.l2_writes, 3);

    // Seed an expired bundle in Project B's L1 cache before a pure L2-hit cook.
    let expired = expired_bundle(project_b.path());
    assert!(expired.is_file());

    let (importers_b, calls_b) = counted_importers();
    let (report_b, stats_b) = cook_project_with_cache_stats(
        project_b.path(),
        ProjectTrust::Untrusted,
        CookOptions::default().with_shared_ddc(ddc_ro.clone()),
        importers_b.clone(),
        || false,
        |_| {},
    )
    .unwrap();
    assert_eq!((report_b.cache_hits, report_b.cache_misses), (3, 0));
    assert_eq!(calls_b.load(Ordering::Relaxed), 0);
    assert_eq!(
        (
            stats_b.l1_hits,
            stats_b.l2_hits,
            stats_b.l2_promotions,
            stats_b.l2_writes
        ),
        (0, 3, 3, 0)
    );
    // Pure L2-hit promotion into L1 must have triggered L1 `prune_configured()`.
    assert!(
        !expired.exists(),
        "expired L1 bundle should be pruned after L2 promotions"
    );

    // Follow-up cook hits promoted L1 directly without triggering unnecessary misses.
    let (report_b2, stats_b2) = cook_project_with_cache_stats(
        project_b.path(),
        ProjectTrust::Untrusted,
        CookOptions::default().with_shared_ddc(ddc_ro),
        importers_b,
        || false,
        |_| {},
    )
    .unwrap();
    assert_eq!((report_b2.cache_hits, report_b2.cache_misses), (3, 0));
    assert_eq!(
        (stats_b2.l1_hits, stats_b2.l2_hits, stats_b2.l2_promotions),
        (3, 0, 0)
    );
}
