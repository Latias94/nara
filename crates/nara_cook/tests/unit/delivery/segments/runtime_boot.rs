use super::*;

#[path = "font_delivery.rs"]
mod font_delivery;

use nara_asset::{
    AssetLoadError, RuntimeAssetBackend, RuntimeAssetSource, SegmentCancellation, SegmentError,
    SegmentGet, SegmentHttpResponse, SegmentSink, SegmentTransport, SegmentedAssetBackend,
};
use nara_scene::cooked::{CookedScene, boot};
use std::sync::{Arc, Mutex};

include!("../../../fixtures/segment_transport.rs");

#[test]
fn web_boot_fixture_matches_cook_and_second_scene_is_only_fetched_on_request() {
    let output = tempfile::tempdir().unwrap();
    let fixture: serde_json::Value =
        serde_json::from_str(include_str!("../../../../src/delivery/web/two-scenes.json")).unwrap();
    let hex = |bytes: &[u8]| {
        bytes
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
    };
    let pack = two_scene_pack(b"first scene");
    let packs = export_web(&pack, &scene_ids(), &[], output.path(), &mut || false).unwrap();
    let report = packs.report(output.path());
    assert_eq!(report.manifest, output.path().join("assets.manifest"));
    let manifest_bytes = fs::read(&report.manifest).unwrap();
    assert_eq!(hex(&manifest_bytes), fixture["manifest"].as_str().unwrap());
    #[cfg(feature = "3d")]
    assert_pso_files(output.path(), &pack);
    assert_eq!(report.packs, output.path().join("packs"));
    assert_eq!(report.bytes, manifest_bytes.len() as u64 + packs.bytes);
    assert!(!output.path().join(GAME_ARCHIVE).exists());
    let manifest = AssetBuildManifest::decode(&manifest_bytes).unwrap();
    for (id, descriptor) in std::iter::once(manifest.boot())
        .chain(manifest.segments())
        .enumerate()
    {
        let bytes = fs::read(output.path().join(descriptor.relative_url())).unwrap();
        assert_eq!(hex(&bytes), fixture["packs"][id].as_str().unwrap());
        let archive = NpakArchive::from_bytes(bytes).unwrap();
        assert!(
            pack.paths
                .values()
                .all(|path| archive.resolve_path(path).is_none())
        );
    }
    let requests = Arc::new(Mutex::new(Vec::new()));
    let backend = SegmentedAssetBackend::new(
        manifest,
        StaticGet {
            root: output.path().to_owned(),
            requests: requests.clone(),
        },
        SegmentBudgetConfig::default(),
    );
    let cancel = SegmentCancellation::default();
    ready(backend.request_segment(SegmentId::BOOT, &cancel)).unwrap();
    assert_eq!(
        boot::entry_scene(&RuntimeAssetSource::new(backend.clone())).unwrap(),
        key(1)
    );
    assert_eq!(
        backend
            .read_resident(key(1), Some(NpakEntryKind::Scene))
            .unwrap()
            .bytes,
        b"first scene"
    );
    assert!(matches!(
        backend.read_resident(key(2), None),
        Err(AssetLoadError::NotResident { .. })
    ));
    assert_eq!(*requests.lock().unwrap(), [SegmentId::BOOT]);
    ready(backend.request_product(key(2), &cancel)).unwrap();
    assert_eq!(
        backend
            .read_resident(key(2), Some(NpakEntryKind::Scene))
            .unwrap()
            .bytes,
        b"second scene"
    );
    assert_eq!(*requests.lock().unwrap(), [SegmentId::BOOT, SegmentId(1)]);
}

#[test]
fn renamed_and_reordered_delivery_scenes_boot_on_desktop_and_web() {
    use crate::{
        delivery::{CookPolicy, ExportTarget, cook_project, prepare},
        process::ProjectTrust,
        project::read_manifest_config,
    };

    let directory = tempfile::tempdir().unwrap();
    let project = directory.path();
    let assets = project.join("assets");
    fs::create_dir(&assets).unwrap();
    for (name, key) in [("first", key(1)), ("second", key(2))] {
        let id = key.source_id();
        fs::write(
            assets.join(format!("{name}.scene.ron")),
            format!(r#"Scene(version: 1, id: "{id}", entities: [])"#),
        )
        .unwrap();
        fs::write(
            assets.join(format!("{name}.scene.ron.meta")),
            format!(r#"AssetMeta(id: "{id}", importer: "nara.scene", settings: ())"#),
        )
        .unwrap();
    }
    for (first, second, selected) in [
        ("first.scene.ron", "second.scene.ron", key(1)),
        ("renamed.scene.ron", "second.scene.ron", key(1)),
        ("second.scene.ron", "renamed.scene.ron", key(2)),
    ] {
        if first == "renamed.scene.ron" {
            for suffix in [".scene.ron", ".scene.ron.meta"] {
                fs::rename(
                    assets.join(format!("first{suffix}")),
                    assets.join(format!("renamed{suffix}")),
                )
                .unwrap();
            }
        }
        fs::write(project.join("nara.toml"), format!(
            "[project]\nname = 'Fixture'\nversion = '0.1.0'\n[delivery]\nscenes = ['{first}', '{second}']\n"
        )).unwrap();

        let trust = ProjectTrust::Untrusted;
        let report = cook_project(project, trust, || false, |_| {}).unwrap();
        let host = boot::open_scene_archive(report.archive).unwrap();
        let manifest = read_manifest_config(project).unwrap();
        let mut cooker = prepare(
            &crate::project::AuthoringSession::from_manifest(project, manifest.clone()).unwrap(),
            Some(
                &crate::delivery::ExportPlan::resolve(
                    manifest.delivery.as_ref().unwrap(),
                    None,
                    Some(ExportTarget::Web),
                )
                .unwrap(),
            ),
            CookPolicy::from(trust),
            &mut || false,
            &mut |_| {},
        )
        .unwrap();
        let roots = cooker
            .resolve_roots(manifest.delivery.as_ref().unwrap(), &mut || false)
            .unwrap();
        let pack = cooker
            .build_pack(&roots.scenes, &roots.assets, &mut || false)
            .unwrap();
        let output = tempfile::tempdir().unwrap();
        let published = export_web(
            &pack,
            &roots.scenes,
            &roots.boot_assets,
            output.path(),
            &mut || false,
        )
        .unwrap();
        let backend = SegmentedAssetBackend::new(
            published.manifest,
            StaticGet {
                root: output.path().into(),
                requests: Arc::default(),
            },
            SegmentBudgetConfig::default(),
        );
        ready(backend.request_segment(SegmentId::BOOT, &SegmentCancellation::default())).unwrap();
        let web = RuntimeAssetSource::new(backend);
        let read_entry = |source: &RuntimeAssetSource| {
            let entry = boot::entry_scene(source).unwrap();
            assert_eq!(entry, selected);
            let bytes = source
                .backend()
                .read_resident(entry, Some(NpakEntryKind::Scene))
                .unwrap()
                .bytes;
            CookedScene::parse(&bytes).unwrap();
            bytes
        };
        assert_eq!(read_entry(&host), read_entry(&web));
    }
}
