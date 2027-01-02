use nara_asset::{
    AssetProductRef, NpakEntryKind,
    cooked::{AssetBuildManifest, NpakArchive, NpakCompression, SegmentId},
};
use nara_core::{AssetId, ProjectWorkspaceLayout};
use std::{fs, path::Path};

#[test]
fn stream_audio_referenced_by_a_boot_table_stays_deferred_in_cook_and_preview() {
    use nara_asset::AssetDependencyKind;
    use nara_audio::{
        AudioStream, AudioStreamFormat, AudioStreamPlayer, cooked_audio_fits_static_limit,
    };
    use nara_cook::delivery::cook_project;
    use nara_cook::preview::mount_project_source;
    use nara_cook::process::ProjectTrust;
    use nara_core::{DocumentId, EntityUuid};
    use nara_reflect::ComponentSchemaCatalog;
    use nara_scene::authoring::{SceneDocument, SceneEntity};

    const ENTRY: &str = "0513a100-1111-7000-8000-000000000091";
    const MUSIC: &str = "0513a100-1111-7000-8000-000000000092";
    const NODE: &str = "0513a100-1111-7000-8000-000000000093";
    const TABLE: &str = "0513a100-1111-7000-8000-000000000094";

    let temp = tempfile::tempdir().unwrap();
    let project = temp.path();
    let assets = project.join("assets");
    fs::create_dir(&assets).unwrap();
    fs::write(
        project.join("nara.toml"),
        format!(
            "[project]\nname = 'Web Boot'\nversion = '0.1.0'\n[delivery]\nscenes = ['{ENTRY}']\nboot_assets = ['{TABLE}']\n"
        ),
    )
    .unwrap();
    let entry_id: AssetId = ENTRY.parse().unwrap();
    let music_id: AssetId = MUSIC.parse().unwrap();
    let schemas = nara_cook::schema::scene_schemas(&ComponentSchemaCatalog::default()).unwrap();
    let mut doc = SceneDocument::new(DocumentId::try_from_uuid(entry_id.as_uuid()).unwrap());
    let mut entity = SceneEntity::new(NODE.parse::<EntityUuid>().unwrap(), "Bgm");
    entity.set(&AudioStreamPlayer::new(music_id)).unwrap();
    doc.entities.push(entity);
    fs::write(
        assets.join("entry.scene.ron"),
        doc.to_ron_with(&schemas).unwrap(),
    )
    .unwrap();
    fs::write(
        assets.join("entry.scene.ron.meta"),
        format!(r#"AssetMeta(id: "{ENTRY}", importer: "nara.scene", settings: ())"#),
    )
    .unwrap();
    fs::write(
        assets.join("music.ogg"),
        include_bytes!("../fixtures/long-stream.ogg"),
    )
    .unwrap();
    fs::write(
        assets.join("music.ogg.meta"),
        format!(r#"AssetMeta(id: "{MUSIC}", importer: "nara.audio", settings: ())"#),
    )
    .unwrap();
    fs::write(
        assets.join("music.table.ron"),
        format!(
            r#"(
        version: 1,
        table_id: "music",
        primary_key: "name",
        columns: [(name: "name", kind: String), (name: "audio", kind: AssetRef)],
        rows: [{{"name": "background", "audio": "{MUSIC}"}}],
    )"#
        ),
    )
    .unwrap();
    fs::write(
        assets.join("music.table.ron.meta"),
        format!(r#"AssetMeta(id: "{TABLE}", importer: "nara.data-table", settings: ())"#,),
    )
    .unwrap();

    let table_id = TABLE.parse().unwrap();
    let preview = mount_project_source(project, &ComponentSchemaCatalog::default()).unwrap();
    let table = preview
        .backend()
        .read_product(
            AssetProductRef::primary(table_id),
            Some(NpakEntryKind::DataTable),
        )
        .unwrap();
    assert!(table.dependency_edges.iter().any(|edge| {
        edge.target == AssetProductRef::primary(music_id) && edge.kind == AssetDependencyKind::Weak
    }));

    let report = cook_project(project, ProjectTrust::Untrusted, || false, |_| {}).unwrap();
    let segmented = report.segmented.expect("segmented delivery report");
    let manifest = AssetBuildManifest::decode(&fs::read(&segmented.manifest).unwrap()).unwrap();
    assert_eq!(manifest.boot().product_count, 3);
    assert!(manifest.boot().dependencies.is_empty());
    let boot_archive = NpakArchive::open(
        segmented
            .manifest
            .parent()
            .unwrap()
            .join(manifest.boot().relative_url()),
    )
    .unwrap();
    assert!(boot_archive.entry(entry_id).is_some());
    assert!(boot_archive.entry(table_id).is_some());
    assert!(
        boot_archive.entry(music_id).is_none(),
        "deferred AudioStreamPlayer clip must not enter BOOT segment"
    );
    let music_entry = manifest
        .index()
        .get(&AssetProductRef::primary(music_id))
        .expect("deferred clip packaged in its own on-demand segment");
    assert_ne!(music_entry.segment, SegmentId::BOOT);
    let single_pack = NpakArchive::open(report.archive).unwrap();
    let cooked = single_pack.read(music_id).unwrap();
    assert!(!cooked_audio_fits_static_limit(&cooked).unwrap());
    assert_eq!(
        AudioStream::from_cooked(cooked).unwrap().format(),
        AudioStreamFormat::Vorbis
    );
}

#[test]
fn cook_streaming_compression_policy_applies_on_cold_and_warm_nic1_cache() {
    use nara_cook::{delivery::cook_project, process::ProjectTrust};

    const SCENE_ID: &str = "0193f500-1111-7000-8000-000000000001";
    const LARGE_TEX_ID: &str = "0193f500-1111-7000-8000-000000000002";
    const SMALL_TEX_ID: &str = "0193f500-1111-7000-8000-000000000003";
    const OGG_ID: &str = "0193f500-1111-7000-8000-000000000004";
    const WAV_ID: &str = "0193f500-1111-7000-8000-000000000005";

    let temp = tempfile::tempdir().unwrap();
    let project = temp.path();
    fs::write(
        project.join("nara.toml"),
        format!(
            "[project]\nname = \"StreamPolicy\"\nversion = \"0.1.0\"\n[delivery]\nscenes = [\"{SCENE_ID}\"]\nboot_assets = [\"{LARGE_TEX_ID}\", \"{SMALL_TEX_ID}\", \"{OGG_ID}\", \"{WAV_ID}\"]\n"
        ),
    )
    .unwrap();
    let assets = project.join("assets");
    fs::create_dir(&assets).unwrap();

    // Minimal valid empty scene.
    fs::write(
        assets.join("entry.scene.ron"),
        format!(r#"Scene(version: 1, id: "{SCENE_ID}", assets: {{}}, entities: [])"#),
    )
    .unwrap();
    fs::write(
        assets.join("entry.scene.ron.meta"),
        format!(r#"AssetMeta(id: "{SCENE_ID}", importer: "nara.scene", settings: ())"#),
    )
    .unwrap();

    // 256x256 incompressible noise PNG with mipmaps -> multi-mip NIMG > 64 KiB -> outer None!
    let large_rgba: Vec<u8> = (0usize..(256 * 256 * 4))
        .map(|i| ((i.wrapping_mul(251) ^ (i >> 5) ^ (i.wrapping_mul(17))) & 0xFF) as u8)
        .collect();
    let large_png = nara_asset::image::encode_rgba8_png(256, 256, &large_rgba).unwrap();
    fs::write(assets.join("large.png"), large_png).unwrap();
    fs::write(
        assets.join("large.png.meta"),
        format!(
            r#"AssetMeta(id: "{LARGE_TEX_ID}", importer: "nara.image", settings: (mipmaps: true, container_compression: None))"#
        ),
    )
    .unwrap();

    // 32x32 solid single-mip PNG with raw NIMG -> small single-mip -> outer LZ4!
    let small_png = nara_asset::image::encode_rgba8_png(32, 32, &vec![0x5A; 32 * 32 * 4]).unwrap();
    fs::write(assets.join("small.png"), small_png).unwrap();
    fs::write(
        assets.join("small.png.meta"),
        format!(
            r#"AssetMeta(id: "{SMALL_TEX_ID}", importer: "nara.image", settings: (mipmaps: false, container_compression: None))"#
        ),
    )
    .unwrap();

    // Ogg Vorbis audio -> streamable NAUD -> outer None!
    fs::write(
        assets.join("track.ogg"),
        include_bytes!("../fixtures/long-stream.ogg"),
    )
    .unwrap();
    fs::write(
        assets.join("track.ogg.meta"),
        format!(r#"AssetMeta(id: "{OGG_ID}", importer: "nara.audio", settings: ())"#),
    )
    .unwrap();

    // Compressible PCM WAV audio -> static NAUD -> outer LZ4!
    let pcm_samples = vec![0x12u8; 4096];
    let mut wav = b"RIFF".to_vec();
    wav.extend_from_slice(&(36 + pcm_samples.len() as u32).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt \x10\0\0\0");
    wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
    wav.extend_from_slice(&1u16.to_le_bytes()); // mono
    wav.extend_from_slice(&8_000u32.to_le_bytes());
    wav.extend_from_slice(&(8_000u32 * 2).to_le_bytes());
    wav.extend_from_slice(&2u16.to_le_bytes());
    wav.extend_from_slice(&16u16.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&(pcm_samples.len() as u32).to_le_bytes());
    wav.extend_from_slice(&pcm_samples);
    fs::write(assets.join("cue.wav"), wav).unwrap();
    fs::write(
        assets.join("cue.wav.meta"),
        format!(r#"AssetMeta(id: "{WAV_ID}", importer: "nara.audio", settings: ())"#),
    )
    .unwrap();

    let assert_compressions = |archive_path: &Path| {
        let archive = NpakArchive::open(archive_path).unwrap();
        let large_entry = archive.entry(LARGE_TEX_ID.parse().unwrap()).unwrap();
        assert!(large_entry.uncompressed_len > 64 * 1024);
        assert_eq!(
            large_entry.compression,
            NpakCompression::None,
            "multi-mip NIMG > 64 KiB must stay outer-uncompressed for positional range reads"
        );
        let small_entry = archive.entry(SMALL_TEX_ID.parse().unwrap()).unwrap();
        assert_eq!(
            small_entry.compression,
            NpakCompression::Lz4,
            "single-mip small raw NIMG should still compress normally"
        );
        let ogg_entry = archive.entry(OGG_ID.parse().unwrap()).unwrap();
        assert_eq!(
            ogg_entry.compression,
            NpakCompression::None,
            "Ogg Vorbis NAUD must stay outer-uncompressed for reopenable slice streaming"
        );
        let wav_entry = archive.entry(WAV_ID.parse().unwrap()).unwrap();
        assert_eq!(
            wav_entry.compression,
            NpakCompression::Lz4,
            "PCM WAV NAUD should still compress normally"
        );
    };

    // Cold cook (NIC1 cache miss).
    let cold = cook_project(project, ProjectTrust::Untrusted, || false, |_| {}).unwrap();
    assert!(cold.cache_misses > 0);
    assert_compressions(&cold.archive);

    // Warm cook (NIC1 cache hit): remove cooked archive so Cook re-packs from NIC1 cache!
    fs::remove_dir_all(ProjectWorkspaceLayout::new(project).cook_dir()).unwrap();
    let warm = cook_project(project, ProjectTrust::Untrusted, || false, |_| {}).unwrap();
    assert!(
        warm.cache_hits > 0,
        "expected NIC1 cache hits on second cook"
    );
    assert_compressions(&warm.archive);
}
