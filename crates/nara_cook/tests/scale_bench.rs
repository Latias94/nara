#![cfg(all(
    feature = "delivery",
    any(target_os = "linux", target_os = "macos", windows)
))]

use nara_asset::{
    RuntimeAssetSource,
    cook::ImportCache,
    cooked::{AssetBuildManifest, NpakArchive},
    image::{ImageAssetLoader, encode_rgba8_png},
    prepare_asset,
};
use nara_cook::{delivery::cook_project, process::ProjectTrust};
use nara_core::AssetId;
use std::{fs, path::Path, time::Instant};

const COUNT: usize = 1024;
const EDIT: usize = COUNT / 2;

fn pixel(i: usize, edited: bool) -> [u8; 4] {
    [i as u8, (i >> 8) as u8, u8::from(edited && i == EDIT), 255]
}

fn write_image(assets: &Path, i: usize, edited: bool) {
    fs::write(
        assets.join(format!("tile{i}.png")),
        encode_rgba8_png(1, 1, &pixel(i, edited)).unwrap(),
    )
    .unwrap();
}

fn check_archive(path: &Path, ids: &[AssetId], edited: bool) -> f64 {
    let start = Instant::now();
    let source = RuntimeAssetSource::from_npak_archive(NpakArchive::open(path).unwrap().into());
    let open_ms = start.elapsed().as_secs_f64() * 1000.0;
    // An odd stride permutes the entire power-of-two corpus independently of archive order.
    for n in 0..COUNT {
        let i = (n * 317) % COUNT;
        let loaded = prepare_asset(&source, ids[i], &ImageAssetLoader).unwrap();
        assert_eq!(loaded.value().pixels(), pixel(i, edited), "tile {i}");
    }
    open_ms
}

#[test]
fn scale_bench() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path();
    let assets = root.join("assets");
    fs::create_dir(&assets).unwrap();
    let mut ids = Vec::new();
    let mut manifest =
        String::from("[project]\nname = 'Scale'\nversion = '0.1.0'\n[delivery]\nassets = [\n");
    for i in 0..COUNT {
        let id = format!("0193a100-1111-7000-8000-{i:012x}");
        ids.push(id.parse().unwrap());
        manifest.push_str(&format!("'{id}',\n"));
        write_image(&assets, i, false);
        fs::write(
            assets.join(format!("tile{i}.png.meta")),
            format!(r#"AssetMeta(id: "{id}", importer: "nara.image", settings: ())"#),
        )
        .unwrap();
    }
    manifest.push_str("]\n");
    fs::write(root.join("nara.toml"), manifest).unwrap();
    let cook = || cook_project(root, ProjectTrust::Untrusted, || false, |_| {}).unwrap();
    let start = Instant::now();
    let cold = cook();
    let cold_ms = start.elapsed().as_millis();
    assert_eq!(
        (cold.assets, cold.cache_hits, cold.cache_misses),
        (COUNT, 0, COUNT)
    );
    let read_manifest = || {
        AssetBuildManifest::decode(&fs::read(&cold.segmented.as_ref().unwrap().manifest).unwrap())
            .unwrap()
    };
    let original = read_manifest();
    assert_eq!(original.index().len(), COUNT);
    check_archive(&cold.archive, &ids, false);
    let bundles = || {
        fs::read_dir(nara_core::ProjectWorkspaceLayout::new(root).import_cache_dir())
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.extension().is_some_and(|s| s == "bin"))
    };
    assert_eq!(
        bundles()
            .inspect(|p| assert!(fs::read(p).unwrap().starts_with(b"NIC1")))
            .count(),
        COUNT
    );

    write_image(&assets, EDIT, true);
    let start = Instant::now();
    let warm = cook();
    let warm_ms = start.elapsed().as_millis();
    assert_eq!(
        (warm.assets, warm.cache_hits, warm.cache_misses),
        (COUNT, COUNT - 1, 1)
    );
    let updated = read_manifest();
    assert_ne!(updated.build_id(), original.build_id());
    let open_ms = check_archive(&warm.archive, &ids, true);
    let expected = fs::read(&warm.archive).unwrap();

    const BUDGET: u64 = 32 * 1024;
    let cache = ImportCache::new(root).unwrap().with_max_cache_bytes(BUDGET);
    let report = cache.prune_configured().unwrap();
    assert!(
        report.removed_entries > 0 && report.retained_bytes > 0 && report.retained_bytes <= BUDGET
    );
    assert_eq!(
        bundles().map(|p| p.metadata().unwrap().len()).sum::<u64>(),
        report.retained_bytes
    );
    let recovered = cook();
    assert!(recovered.cache_hits > 0 && recovered.cache_misses > 0);
    assert_eq!(recovered.cache_hits + recovered.cache_misses, COUNT);
    assert_eq!(fs::read(recovered.archive).unwrap(), expected);
    assert_eq!(read_manifest(), updated);
    println!(
        "scale_bench: assets={COUNT} cold_cook_ms={cold_ms} warm_recook_ms={warm_ms} npak_open_ms={open_ms:.3}"
    );
}
