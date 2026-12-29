use std::{error::Error as _, fs, io::ErrorKind, path::Path};

use nara_asset::{
    AssetDatabaseError, AssetId, AssetImporter, AssetMeta, AssetMetaError, AssetPath,
    AssetPathScope, AssetRef, AssetScanError, AssetScanMode, AssetScanOptions, AssetSourceKind,
    AssetSourcePath, ImportContext, ImportError, ImportedBundle, ImporterRegistry, NpakEntryKind,
    ProjectAssetDatabase, SuffixClassification, classify_authoring_suffix,
    requires_cooked_importer,
    source::{ProjectAssetSource, asset_id_path, read_asset},
};
use nara_core::vfs::{AssetSource, DirAssetSource, VfsPath};
use serde::Deserialize;

const FIXTURE_ID: &str = "0193a100-1111-7000-8000-000000000001";

fn path(value: &str) -> AssetSourcePath {
    AssetSourcePath::new(value).unwrap()
}

fn write(root: &Path, path: &str, bytes: impl AsRef<[u8]>) {
    let file = root.join(path);
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(file, bytes).unwrap();
}

fn scan(root: &Path, mode: AssetScanMode) -> Result<ProjectAssetDatabase, AssetScanError> {
    ProjectAssetDatabase::scan(root, &[path("assets")], mode)
}

fn fixture_meta(importer: &str) -> String {
    format!("AssetMeta(id: \"{FIXTURE_ID}\", importer: \"{importer}\", settings: ())\n")
}

struct SuffixImporter(&'static str, &'static [&'static str]);

impl AssetImporter for SuffixImporter {
    fn id(&self) -> &str {
        self.0
    }
    fn version(&self) -> &str {
        "1"
    }
    fn extensions(&self) -> &[&str] {
        self.1
    }
    fn import(&self, _: &[u8], _: &ImportContext<'_>) -> Result<ImportedBundle, ImportError> {
        unreachable!("discovery only reads extension metadata")
    }
}

#[test]
fn discovery_does_not_create_sidecars_in_a_hidden_mount() {
    let root = tempfile::tempdir().unwrap();
    write(root.path(), ".git/HEAD", b"ref: refs/heads/main\n");
    assert!(matches!(
        ProjectAssetDatabase::scan(root.path(), &[path(".git")], AssetScanMode::Discover),
        Err(AssetScanError::InvalidEntry { .. }),
    ));
    assert!(!root.path().join(".git/HEAD.meta").exists());
}

#[test]
fn project_and_asset_root_ignore_files_apply_to_all_scan_modes() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    write(
        root,
        ".naraignore",
        "\u{feff} # workspace files\r\n\r\n assets/raw/ \r\n*.blend\r\nThumbs.db\r\n",
    );
    write(
        root,
        "assets/.naraignore",
        "*.txt\ndraft.csv\nrefs/source/\n",
    );
    let ignored = [
        "assets/raw/nested/table.po",
        "assets/refs/source/ship.png",
        "assets/sub/scene.BLEND",
        "assets/sub/draft.csv",
        "assets/sub/Thumbs.db",
        "assets/notes.txt",
    ];
    for name in ignored {
        write(root, name, []);
    }
    write(root, "assets/sub/draft.csv.meta", "ignored invalid sidecar");
    write(root, "assets/deleted.txt.meta", "ignored orphan");

    let included = [
        "assets/kit.blend/sprite.png",
        "assets/raw-output/ship.png",
        "shared/notes.txt",
    ];
    for name in included {
        write(root, name, []);
    }
    let roots = [
        path("assets/raw/nested"),
        path("assets/refs/source"),
        path("shared"),
        path("assets"),
    ];
    let directory = DirAssetSource::new(root).unwrap();
    let initial = ProjectAssetDatabase::scan_read_only(&directory, &roots).unwrap();
    assert_eq!(initial.errors.len(), included.len());
    for (error, expected) in initial.errors.iter().zip(included) {
        assert!(
            matches!(error, AssetScanError::MissingSidecar { path } if path.as_str() == expected)
        );
    }

    let discovered = ProjectAssetDatabase::scan(root, &roots, AssetScanMode::Discover).unwrap();
    assert!(
        discovered
            .records()
            .map(|record| record.path().as_str())
            .eq(included)
    );
    assert_eq!(
        ProjectAssetDatabase::scan(root, &roots, AssetScanMode::ReadOnly).unwrap(),
        discovered
    );
    let report = ProjectAssetDatabase::scan_read_only(&directory, &roots).unwrap();
    assert_eq!(report.database, discovered);
    assert!(report.errors.is_empty());
    for name in ignored
        .into_iter()
        .filter(|&name| name != "assets/sub/draft.csv")
    {
        assert!(!root.join(format!("{name}.meta")).exists());
    }
    assert_eq!(
        fs::read_to_string(root.join("assets/sub/draft.csv.meta")).unwrap(),
        "ignored invalid sidecar"
    );
    assert_eq!(
        fs::read_to_string(root.join("assets/deleted.txt.meta")).unwrap(),
        "ignored orphan"
    );
}

#[test]
fn scan_options_apply_with_custom_importers_and_to_read_only_reports() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    for name in [
        "assets/data.csv",
        "assets/raw/table.po",
        "assets/art.psd",
        "assets/Thumbs.db",
        "assets/notes/ticket.txt",
        "assets/ticket.txt",
    ] {
        write(root, name, []);
    }
    let roots = [path("assets")];
    let options = AssetScanOptions {
        ignore_patterns: ["raw/", "*.psd", "Thumbs.db", "assets/notes/ticket.txt"]
            .map(str::to_owned)
            .into(),
    };
    let mut importers = ImporterRegistry::default();
    importers
        .register(SuffixImporter("custom.csv", &["csv"]))
        .unwrap();
    let database = ProjectAssetDatabase::scan_with_options_and_importers(
        root,
        &roots,
        AssetScanMode::Discover,
        &options,
        &importers,
    )
    .unwrap();
    assert_eq!(database.records().len(), 2);
    assert_eq!(
        database
            .record_for_path(&path("assets/data.csv"))
            .unwrap()
            .meta()
            .unwrap()
            .importer(),
        "custom.csv"
    );
    assert!(
        database
            .record_for_path(&path("assets/ticket.txt"))
            .is_some()
    );
    assert_eq!(
        ProjectAssetDatabase::scan_with_options(root, &roots, AssetScanMode::ReadOnly, &options)
            .unwrap(),
        database,
    );
    let directory = DirAssetSource::new(root).unwrap();
    let report =
        ProjectAssetDatabase::scan_read_only_with_options(&directory, &roots, &options).unwrap();
    assert!(report.errors.is_empty());
    assert_eq!(report.database, database);
}

#[test]
fn invalid_ignore_configuration_fails_before_discovery_writes_sidecars() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    write(root, "assets/ship.png", []);
    let options = AssetScanOptions {
        ignore_patterns: vec!["../raw/".into()],
    };
    assert!(matches!(
        ProjectAssetDatabase::scan_with_options(root, &[path("assets")], AssetScanMode::Discover, &options),
        Err(AssetScanError::InvalidIgnorePattern { pattern, .. }) if pattern == "../raw/",
    ));

    let ignore = "assets/.naraignore";
    for invalid in [
        b"# comment\n/**/".as_slice(),
        &[0xff],
        &vec![b' '; 256 * 1024 + 1],
    ] {
        write(root, ignore, invalid);
        assert!(matches!(
            scan(root, AssetScanMode::Discover),
            Err(AssetScanError::Io { path, .. }) if path.ends_with(ignore),
        ));
    }
    assert!(!root.join("assets/ship.png.meta").exists());
}

#[cfg(unix)]
#[test]
fn ignore_files_cannot_be_read_through_symlinks() {
    let root = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    write(root.path(), "assets/ship.png", []);
    write(outside.path(), "exclude", "*.png\n");
    for relative in [".naraignore", "assets/.naraignore"] {
        let link = root.path().join(relative);
        std::os::unix::fs::symlink(outside.path().join("exclude"), &link).unwrap();
        assert!(matches!(
            scan(root.path(), AssetScanMode::Discover),
            Err(AssetScanError::Io { path, .. }) if path.ends_with(relative),
        ));
        fs::remove_file(link).unwrap();
    }
    assert!(!root.path().join("assets/ship.png.meta").exists());
}

#[test]
fn default_discovery_uses_fret_importers_and_preserves_existing_sidecars() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let sources = [
        ("assets/hud.FRET", "nara.fret"),
        ("assets/hud.Atlas.JSON", "nara.fret-atlas"),
        ("assets/effect.UI.WGSL", "nara.fret-shader"),
        ("assets/effect.UI.WESL", "nara.fret-shader"),
        ("assets/legacy.fret", "nara.raw"),
    ];
    for (file, _) in sources {
        write(root, file, []);
    }
    let existing = fixture_meta("nara.raw");
    write(root, "assets/legacy.fret.meta", &existing);

    let database = scan(root, AssetScanMode::Discover).unwrap();
    for (file, importer) in sources {
        let meta = database
            .record_for_path(&path(file))
            .unwrap()
            .meta()
            .unwrap();
        assert_eq!(meta.importer(), importer, "{file}");
    }
    assert_eq!(
        fs::read_to_string(root.join("assets/legacy.fret.meta")).unwrap(),
        existing
    );
}

#[test]
fn discovery_classifies_normalized_assets_and_shader_libraries() {
    use NpakEntryKind::*;

    let root = tempfile::tempdir().unwrap();
    let sources = [
        ("png", "nara.image", Some(Image)),
        ("jpg", "nara.image", Some(Image)),
        ("jpeg", "nara.image", Some(Image)),
        ("webp", "nara.image", Some(Image)),
        ("hdr", "nara.hdr-image", Some(Image)),
        ("exr", "nara.hdr-image", Some(Image)),
        ("ogg", "nara.audio", Some(Audio)),
        ("opus", "nara.audio", Some(Audio)),
        ("wav", "nara.audio", Some(Audio)),
        ("audiomix.ron", "nara.audio-mix", Some(AudioMix)),
        ("mat2d.ron", "nara.material-2d", Some(Material2d)),
        (
            "mat3d.ron",
            "nara.material-3d",
            Some(NpakEntryKind::Material3d),
        ),
        ("mesh2d.ron", "nara.mesh2d", Some(Mesh2d)),
        (
            "flipbook.ron",
            "nara.sprite-animation",
            Some(SpriteAnimation),
        ),
        (
            "anim.ron",
            "nara.property-animation",
            Some(PropertyAnimation),
        ),
        (
            "animgraph.ron",
            "nara.animation-graph",
            Some(AnimationGraph),
        ),
        ("timeline.ron", "nara.timeline", Some(Timeline)),
        ("loc.ron", "nara.localization", Some(LocalizationCatalog)),
        ("table.ron", "nara.data-table", Some(DataTable)),
        ("dialogue.ron", "nara.dialogue", Some(Dialogue)),
        ("quest.ron", "nara.quest", Some(Quest)),
        ("nav2d.ron", "nara.nav-mesh-2d", Some(NavMesh2d)),
        ("nav3d.ron", "nara.nav-mesh-3d", Some(NavMesh3d)),
        ("tileset.ron", "nara.tileset", Some(TileSet)),
        ("ase", "nara.aseprite", Some(SpriteAnimation)),
        ("aseprite", "nara.aseprite", Some(SpriteAnimation)),
        ("aseprite.json", "nara.aseprite", Some(SpriteAnimation)),
        ("tmx", "nara.tiled", Some(TileSet)),
        ("tsx", "nara.tiled-tileset", None),
        ("ldtkl", "nara.ldtk-level", None),
        ("2d.wesl", "nara.shader-2d", Some(Shader2d)),
        ("2d.wgsl", "nara.shader-2d", Some(Shader2d)),
        ("3d.wesl", "nara.shader-3d", Some(Shader3d)),
        ("3d.wgsl", "nara.shader-3d", Some(Shader3d)),
        (
            "post.wesl",
            "nara.post-process-shader",
            Some(PostProcessShader),
        ),
        (
            "post.wgsl",
            "nara.post-process-shader",
            Some(PostProcessShader),
        ),
        ("ui.wesl", "nara.fret-shader", Some(FretShader)),
        ("ui.wgsl", "nara.fret-shader", Some(FretShader)),
        ("wesl", "nara.shader-lib", None),
        ("wgsl", "nara.shader-lib", None),
    ];
    let raw = ["blob.bin", "notice.txt", "dir.2d.wesl/entry"];
    for (suffix, _, _) in sources {
        write(
            root.path(),
            &format!("assets/sample.{}", suffix.to_ascii_uppercase()),
            [],
        );
    }
    for file in raw {
        write(root.path(), &format!("assets/{file}"), []);
    }
    write(root.path(), "assets/not2d.wgsl", []);

    let database = scan(root.path(), AssetScanMode::Discover).unwrap();
    let importer_at = |path| {
        database
            .record_for_path(&path)?
            .meta()
            .map(AssetMeta::importer)
    };
    for (suffix, importer, primary_kind) in sources {
        let file = path(&format!("assets/sample.{}", suffix.to_ascii_uppercase()));
        assert_eq!(importer_at(file.clone()), Some(importer), "{file}");
        assert_eq!(
            classify_authoring_suffix(&file),
            Some(SuffixClassification::Importer {
                suffix,
                importer,
                primary_kind
            }),
            "{file}"
        );
    }
    for file in raw {
        let file = path(&format!("assets/{file}"));
        assert_eq!(classify_authoring_suffix(&file), None, "{file}");
        assert_eq!(importer_at(file), Some("nara.raw"));
    }
    assert_eq!(
        importer_at(path("assets/not2d.wgsl")),
        Some("nara.shader-lib")
    );
}

#[test]
fn raw_cook_guard_protects_known_authoring_formats_but_allows_explicit_raw_ron() {
    for (file, expected) in [
        ("assets/mat.mat2d.RON", true),
        ("assets/custom.RON", false),
        ("assets/a.META", true),
        ("assets/a.PNG", true),
        ("assets/a.KTX2", false),
        ("assets/hook.2D.WESL", true),
        ("assets/hook.POST.WGSL", true),
        ("assets/module.WGSL", true),
        ("assets/ui.FRET", true),
        ("assets/page.ATLAS.JSON", true),
        ("assets/page.NOTATLAS.JSON", false),
        ("assets/a.WESL/module", false),
        ("assets/a.PO", false),
        ("assets/a.CSV", false),
        ("assets/a.BIN", false),
    ] {
        assert_eq!(requires_cooked_importer(&path(file)), expected, "{file}");
    }
}

#[test]
fn ambiguous_sources_do_not_block_discovery_of_other_sidecars() {
    for (filename, suffix, importer) in [
        ("dialogue.PO", "po", "custom.catalog"),
        ("levels.CSV", "csv", "nara.raw"),
    ] {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        let file = path(&format!("assets/{filename}"));
        write(root, file.as_str(), []);
        write(root, "assets/00-unrelated.png", []);

        assert!(matches!(
            scan(root, AssetScanMode::Discover),
            Err(AssetScanError::AmbiguousImporter { path, suffix: matched, reason })
                if path == file && matched == suffix && !reason.is_empty()
        ));
        assert!(!root.join(file.meta_path()).exists());
        assert!(root.join("assets/00-unrelated.png.meta").exists());

        let sidecar = fixture_meta(importer);
        write(root, file.meta_path().as_str(), &sidecar);
        let discovered = scan(root, AssetScanMode::Discover).unwrap();
        let read_only = scan(root, AssetScanMode::ReadOnly).unwrap();
        let report = ProjectAssetDatabase::scan_read_only(
            &DirAssetSource::new(root).unwrap(),
            &[path("assets")],
        )
        .unwrap();
        assert_eq!(read_only, discovered);
        assert_eq!(report.database, discovered);
        assert!(report.errors.is_empty());
        let meta = discovered.record_for_path(&file).unwrap().meta().unwrap();
        assert_eq!(meta.importer(), importer);
        assert_eq!(meta.as_ron(), sidecar);
        assert_eq!(meta.id().to_string(), FIXTURE_ID);
    }
}

#[test]
fn discovery_reports_unsupported_sources_and_preserves_explicit_raw_admission() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let unsupported = [
        "settings.ron",
        "texture.KTX2",
        "photo.PSD",
        "model.fbx",
        "song.flac",
    ];
    for file in unsupported {
        write(root, &format!("assets/{file}"), []);
    }
    write(root, "assets/base.png", []);
    let report = ProjectAssetDatabase::discover_sidecars(
        root,
        &[path("assets")],
        &AssetScanOptions::default(),
        &ImporterRegistry::default(),
    )
    .unwrap();
    assert_eq!(report.database.records().len(), 1);
    assert_eq!(report.errors.len(), unsupported.len());
    assert!(
        report
            .errors
            .iter()
            .all(|error| matches!(error, AssetScanError::UnsupportedDiscovery { .. }))
    );
    assert!(root.join("assets/base.png.meta").is_file());
    assert!(
        unsupported
            .iter()
            .all(|file| !root.join(format!("assets/{file}.meta")).exists())
    );

    write(root, "assets/settings.ron.meta", fixture_meta("nara.raw"));
    let report = ProjectAssetDatabase::discover_sidecars(
        root,
        &[path("assets")],
        &AssetScanOptions::default(),
        &ImporterRegistry::default(),
    )
    .unwrap();
    assert_eq!(report.errors.len(), unsupported.len() - 1);
    assert_eq!(
        report
            .database
            .record_for_path(&path("assets/settings.ron"))
            .unwrap()
            .meta()
            .unwrap()
            .importer(),
        "nara.raw"
    );
}

#[test]
fn glob_negation_reincludes_a_file_and_its_sidecar_below_an_ignored_directory() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    write(root, ".naraignore", "assets/drafts/\nassets/*_wip.png\n");
    write(root, "assets/.naraignore", "!**/keep?.png\n");
    for file in [
        "assets/drafts/sub/keep1.png",
        "assets/drafts/sub/keep12.png",
        "assets/tree_wip.png",
    ] {
        write(root, file, []);
    }
    let database = scan(root, AssetScanMode::Discover).unwrap();
    assert!(
        database
            .records()
            .map(|record| record.path().as_str())
            .eq(["assets/drafts/sub/keep1.png"])
    );
    assert_eq!(scan(root, AssetScanMode::ReadOnly).unwrap(), database);
}

#[test]
fn default_discovery_registers_models_and_preserves_existing_raw_sidecars() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let models = [
        "assets/ship.glb",
        "assets/ship.GLTF",
        "assets/ship.obj",
        "assets/ship.PLY",
        "assets/ship.stl",
    ];
    for file in models {
        write(root, file, []);
    }
    let existing = fixture_meta("nara.raw");
    write(root, "assets/old.glb", []);
    write(root, "assets/old.glb.meta", &existing);

    let database = scan(root, AssetScanMode::Discover).unwrap();
    for model in models {
        let record = database.record_for_path(&path(model)).unwrap();
        assert_eq!(record.meta().unwrap().importer(), "nara.baozi", "{model}");
        assert_eq!(
            record.source_kind(),
            &AssetSourceKind::Other("nara.baozi".into())
        );
    }
    assert_eq!(scan(root, AssetScanMode::ReadOnly).unwrap(), database);
    assert_eq!(
        fs::read_to_string(root.join("assets/old.glb.meta")).unwrap(),
        existing
    );
}

#[test]
fn discovery_indexes_project_paths_and_moving_the_sidecar_preserves_identity() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    for source in [
        "assets/art/ship.PNG",
        "assets/collection.TTC",
        "assets/font.otf",
        "assets/levels/main.nara.scene.ron",
        "assets/levels/props.prefab.ron",
        "assets/nonlinear.POST.WESL",
        "assets/paint.mat2d.ron",
        "assets/program.2D.WESL",
        "assets/program.2D.WGSL",
        "shared/beep.ogg",
        "shared/font.TTF",
        "shared/sweep.wav",
    ] {
        write(root, source, []);
    }
    write(root, "assets/.cache/ignored.png", []);
    write(root, "outside.png", []);

    let original = path("assets/art/ship.PNG");
    assert!(matches!(
        scan(root, AssetScanMode::ReadOnly),
        Err(AssetScanError::MissingSidecar { path }) if path == original
    ));
    assert!(!root.join(original.meta_path()).exists());

    let roots = [
        path("shared"),
        path("assets/art"),
        path("assets"),
        path("missing"),
    ];
    let discovered = ProjectAssetDatabase::scan(root, &roots, AssetScanMode::Discover).unwrap();
    let records = discovered
        .records()
        .map(|record| {
            let meta = record.meta().unwrap();
            let _: () = meta.settings().unwrap();
            assert_eq!(meta.id().as_uuid().get_version_num(), 7);
            assert_eq!(
                fs::read_to_string(root.join(record.path().meta_path())).unwrap(),
                meta.as_ron()
            );
            (
                record.path().as_str(),
                meta.importer(),
                record.source_kind().clone(),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        records,
        [
            ("assets/art/ship.PNG", "nara.image", AssetSourceKind::Image),
            ("assets/collection.TTC", "nara.font", AssetSourceKind::Font),
            ("assets/font.otf", "nara.font", AssetSourceKind::Font),
            (
                "assets/levels/main.nara.scene.ron",
                "nara.scene",
                AssetSourceKind::Scene
            ),
            (
                "assets/levels/props.prefab.ron",
                "nara.prefab",
                AssetSourceKind::Prefab
            ),
            (
                "assets/nonlinear.POST.WESL",
                "nara.post-process-shader",
                AssetSourceKind::Other("nara.post-process-shader".into())
            ),
            (
                "assets/paint.mat2d.ron",
                "nara.material-2d",
                AssetSourceKind::Other("nara.material-2d".into())
            ),
            (
                "assets/program.2D.WESL",
                "nara.shader-2d",
                AssetSourceKind::Other("nara.shader-2d".into())
            ),
            (
                "assets/program.2D.WGSL",
                "nara.shader-2d",
                AssetSourceKind::Other("nara.shader-2d".into())
            ),
            ("shared/beep.ogg", "nara.audio", AssetSourceKind::Audio),
            ("shared/font.TTF", "nara.font", AssetSourceKind::Font),
            ("shared/sweep.wav", "nara.audio", AssetSourceKind::Audio),
        ]
    );
    assert!(!root.join("assets/.cache/ignored.png.meta").exists());
    assert!(!root.join("outside.png.meta").exists());
    assert_eq!(
        ProjectAssetDatabase::scan(root, &roots, AssetScanMode::ReadOnly).unwrap(),
        discovered
    );

    let previous = discovered.record_for_path(&original).unwrap();
    let id = previous.stable_id();
    let sidecar = previous.meta().unwrap().as_ron();
    let renamed = path("assets/levels/hero.png");
    fs::rename(root.join(original.as_str()), root.join(renamed.as_str())).unwrap();
    fs::rename(
        root.join(original.meta_path()),
        root.join(renamed.meta_path()),
    )
    .unwrap();
    let reopened = scan(root, AssetScanMode::ReadOnly).unwrap();
    assert!(reopened.record_for_path(&original).is_none());
    let record = reopened.record_for_stable_id(id).unwrap();
    assert_eq!(record.path(), &renamed);
    assert_eq!(record.meta().unwrap().as_ron(), sidecar);
    let scope = AssetPathScope::under(path("assets"));
    let resolver = reopened.resolver(&scope);
    assert_eq!(
        resolver.record_for_path(&AssetPath::new("levels/hero.png").unwrap()),
        Some(record)
    );
    assert!(matches!(
        resolver.resolve_ref(&AssetRef::path("art/ship.PNG").unwrap()),
        Err(AssetDatabaseError::UnknownPath(_))
    ));
    assert_eq!(
        resolver.resolve_ref(&AssetRef::StableId(id)).unwrap(),
        record
    );
}

#[test]
fn discovery_uses_registered_suffixes_without_altering_existing_sidecars() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    for path in [
        "assets/ship.GLB",
        "assets/ship.gltf",
        "assets/ship.obj",
        "assets/mesh.bin",
        "assets/legacy.obj",
        "assets/enriched.mesh.obj",
    ] {
        write(root, path, b"");
    }
    write(
        root,
        "assets/legacy.obj.meta",
        fixture_meta("custom.existing"),
    );

    let mut importers = ImporterRegistry::new();
    importers
        .register(SuffixImporter("test.model", &["glb", ".GLTF", "obj"]))
        .unwrap();
    importers
        .register(SuffixImporter("test.enriched", &["mesh.obj"]))
        .unwrap();
    assert!(matches!(
        importers.register(SuffixImporter("test.conflict", &["bin", ".OBJ"])),
        Err(ImportError::DuplicateImporterExtension { .. })
    ));
    assert!(importers.get("test.conflict").is_none());

    let database = ProjectAssetDatabase::scan_with_importers(
        root,
        &[path("assets")],
        AssetScanMode::Discover,
        &importers,
    )
    .unwrap();
    for (file, importer) in [
        ("assets/ship.GLB", "test.model"),
        ("assets/ship.gltf", "test.model"),
        ("assets/ship.obj", "test.model"),
        ("assets/mesh.bin", "nara.raw"),
        ("assets/legacy.obj", "custom.existing"),
        ("assets/enriched.mesh.obj", "test.enriched"),
    ] {
        assert_eq!(
            database
                .record_for_path(&path(file))
                .unwrap()
                .meta()
                .unwrap()
                .importer(),
            importer
        );
    }
    assert_eq!(
        fs::read_to_string(root.join("assets/legacy.obj.meta")).unwrap(),
        fixture_meta("custom.existing")
    );
}

#[test]
fn discovery_prefers_the_longest_suffix_and_lets_registrations_claim_ambiguous_files() {
    let root = tempfile::tempdir().unwrap();
    let mut importers = ImporterRegistry::new();
    for (importer, suffixes) in [
        ("custom.base", &["wesl", "ron"][..]),
        ("custom.sprite", &[".2D.WESL"][..]),
        ("custom.effect", &["hdr.post.wesl"][..]),
        ("custom.catalog", &["po", "strings.csv"][..]),
        ("custom.csv", &["csv"][..]),
    ] {
        importers
            .register(SuffixImporter(importer, suffixes))
            .unwrap();
    }
    let cases = [
        ("sample.mat2d.ron", "nara.material-2d"),
        ("sample.ui.wesl", "nara.fret-shader"),
        ("sample.2d.wesl", "custom.sprite"),
        ("sample.HDR.post.WESL", "custom.effect"),
        ("sample.PO", "custom.catalog"),
        ("sample.strings.CSV", "custom.catalog"),
        ("sample.csv", "custom.csv"),
    ];
    for (file, _) in cases {
        write(root.path(), &format!("assets/{file}"), []);
    }
    assert_eq!(
        importers.registered_importer_for_path(&path("assets/sample.ui.wesl")),
        Some(("wesl", "custom.base"))
    );
    assert_eq!(
        importers.registered_importer_for_path(&path("assets/sample.mat2d.ron")),
        Some(("ron", "custom.base"))
    );
    let database = ProjectAssetDatabase::scan_with_importers(
        root.path(),
        &[path("assets")],
        AssetScanMode::Discover,
        &importers,
    )
    .unwrap();
    for (file, importer) in cases {
        let file = path(&format!("assets/{file}"));
        assert_eq!(
            importers.importer_for_path(&file),
            Some(importer),
            "importer_for_path must match discovery for {file}"
        );
        assert_eq!(
            database
                .record_for_path(&file)
                .unwrap()
                .meta()
                .unwrap()
                .importer(),
            importer,
            "{file}"
        );
    }
}

#[test]
fn directory_id_source_resolves_the_registered_file_in_its_virtual_namespace() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    write(root, "assets/ship.png", b"image-source");
    write(root, "assets/ship.png.meta", fixture_meta("nara.image"));
    let id = FIXTURE_ID.parse().unwrap();
    let directory = DirAssetSource::new(root).unwrap();
    let database = scan(root, AssetScanMode::ReadOnly).unwrap();
    let source = ProjectAssetSource::new(&directory, &database);
    assert_eq!(read_asset(&source, id).unwrap(), b"image-source");
    assert_eq!(
        source.list_dir(&VfsPath::ROOT).unwrap(),
        [asset_id_path(id)]
    );
    assert!(!source.exists(&VfsPath::new("assets/ship.png").unwrap()));
    assert!(!source.exists(&VfsPath::new(FIXTURE_ID.replace('-', "")).unwrap()));

    for suffix in ["", ".meta"] {
        fs::rename(
            root.join(format!("assets/ship.png{suffix}")),
            root.join(format!("assets/moved.png{suffix}")),
        )
        .unwrap();
    }
    assert!(!source.exists(&asset_id_path(id)));
    let database = scan(root, AssetScanMode::ReadOnly).unwrap();
    let source = ProjectAssetSource::new(&directory, &database);
    assert_eq!(read_asset(&source, id).unwrap(), b"image-source");
}

#[test]
fn a_custom_importer_keeps_exact_ron_and_its_enum_settings() {
    #[derive(Debug, Deserialize, PartialEq, Eq)]
    struct Settings {
        srgb: bool,
        filter: Filter,
        mipmaps: bool,
    }

    #[derive(Debug, Deserialize, PartialEq, Eq)]
    enum Filter {
        Nearest,
    }

    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    write(root, "assets/sprite.png", []);
    let sidecar = format!(
        r#"// Import defaults for the sprite atlas.
AssetMeta(
    id: "{FIXTURE_ID}",
    importer: "studio.sprite-atlas",
    settings: (
        srgb: true,
        filter: Nearest,
        mipmaps: false,
    ),
)
"#
    );
    write(root, "assets/sprite.png.meta", &sidecar);

    let database = scan(root, AssetScanMode::Discover).unwrap();
    let record = database
        .record_for_path(&path("assets/sprite.png"))
        .unwrap();
    assert_eq!(
        record.source_kind(),
        &AssetSourceKind::Other("studio.sprite-atlas".into())
    );
    let meta = record.meta().unwrap();
    assert_eq!(meta.id(), FIXTURE_ID.parse::<AssetId>().unwrap());
    assert_eq!(meta.as_ron(), sidecar);
    assert_eq!(
        meta.settings::<Settings>().unwrap(),
        Settings {
            srgb: true,
            filter: Filter::Nearest,
            mipmaps: false,
        }
    );
    assert_eq!(
        fs::read_to_string(root.join("assets/sprite.png.meta")).unwrap(),
        sidecar
    );
}

#[test]
fn duplicate_ids_fail_before_creating_any_missing_sidecars() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    for name in [
        "assets/first.png",
        "assets/second.png",
        "assets/000-new.png",
    ] {
        write(root, name, []);
    }
    for name in ["assets/first.png.meta", "assets/second.png.meta"] {
        write(root, name, fixture_meta("nara.image"));
    }
    for mode in [AssetScanMode::ReadOnly, AssetScanMode::Discover] {
        assert!(matches!(
            scan(root, mode),
            Err(AssetScanError::Database(AssetDatabaseError::DuplicateStableId {
                stable_id,
                existing_path,
                new_path,
            })) if stable_id.to_string() == FIXTURE_ID
                && existing_path.as_str() == "assets/first.png"
                && new_path.as_str() == "assets/second.png"
        ));
    }
    assert!(!root.join("assets/000-new.png.meta").exists());
}

#[test]
fn invalid_sidecars_are_never_replaced_or_skipped() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    write(root, "assets/second.png", []);
    let limit = 64 * 1024;
    let mut sidecar = fixture_meta("nara.image").into_bytes();
    sidecar.resize(limit, b' ');
    write(root, "assets/second.png.meta", sidecar);
    let database = scan(root, AssetScanMode::ReadOnly).unwrap();
    let directory = DirAssetSource::new(root).unwrap();
    let source = ProjectAssetSource::new(&directory, &database);
    let id = FIXTURE_ID.parse().unwrap();
    source.open_verified_asset(id).unwrap();

    write(root, "assets/first.png", []);
    for (bytes, expected_error, indexed_error) in [
        (b"\xff".to_vec(), "not UTF-8", ErrorKind::Other),
        (
            vec![0xff; limit + 1],
            "exceeds 64 KiB",
            ErrorKind::FileTooLarge,
        ),
        (
            b"AssetMeta(settings: ())".to_vec(),
            "invalid RON",
            ErrorKind::Other,
        ),
        (
            fixture_meta("nara.image")
                .replace(FIXTURE_ID, "00000000-0000-0000-0000-000000000000")
                .into_bytes(),
            "must not be nil",
            ErrorKind::Other,
        ),
    ] {
        write(root, "assets/second.png.meta", &bytes);
        let error = scan(root, AssetScanMode::Discover).unwrap_err();
        assert!(
            matches!(error, AssetScanError::InvalidSidecar { ref path, .. }
                if path.as_str() == "assets/second.png.meta")
        );
        assert!(error.to_string().contains(expected_error), "{error}");
        let indexed = source.open_verified_asset(id).unwrap_err();
        assert_eq!(indexed.kind(), indexed_error, "{indexed}");
        if expected_error == "not UTF-8" {
            assert!(indexed.to_string().contains("invalid utf-8"), "{indexed}");
        }
        if expected_error == "invalid RON" {
            let diagnostic = error
                .source()
                .and_then(|source| source.downcast_ref::<AssetMetaError>())
                .and_then(std::error::Error::source)
                .and_then(|source| source.downcast_ref::<ron::error::SpannedError>());
            assert!(diagnostic.is_some(), "{error}");
        }
        assert_eq!(
            fs::read(root.join("assets/second.png.meta")).unwrap(),
            bytes
        );
        assert!(!root.join("assets/first.png.meta").exists());
    }
    write(
        root,
        "assets/second.png.meta",
        fixture_meta("nara.image").replace(FIXTURE_ID, "0193a100-1111-7000-8000-000000000002"),
    );
    let error = source.open_verified_asset(id).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::InvalidData);
    assert_eq!(
        error.to_string(),
        "sidecar identity changed since discovery"
    );
    assert!(matches!(
        AssetMeta::from_ron(fixture_meta("not an importer")),
        Err(AssetMetaError::InvalidImporter)
    ));
}

#[test]
fn a_sidecar_without_an_exact_source_is_orphaned() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    write(root, "assets/ship.png", []);
    write(root, "assets/Ship.png.meta", fixture_meta("nara.image"));
    assert!(matches!(
        scan(root, AssetScanMode::Discover),
        Err(AssetScanError::OrphanSidecar { path }) if path.as_str() == "assets/Ship.png.meta"
    ));
    assert_eq!(fs::read_dir(root.join("assets")).unwrap().count(), 2);
}

#[cfg(target_os = "linux")]
#[test]
fn case_collisions_are_rejected_even_without_sidecars() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    write(root, "assets/Ship/art.png", []);
    write(root, "assets/ship/tiles.png", []);
    assert!(matches!(
        scan(root, AssetScanMode::Discover),
        Err(AssetScanError::Database(
            AssetDatabaseError::CaseInsensitivePathCollision { existing_path, new_path }
        )) if existing_path.as_str() == "assets/Ship" && new_path.as_str() == "assets/ship"
    ));
    assert!(!root.join("assets/Ship/art.png.meta").exists());
    assert!(!root.join("assets/ship/tiles.png.meta").exists());
}

#[cfg(unix)]
#[test]
fn directory_links_are_not_scanned_or_used_for_writes() {
    let root = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    write(outside.path(), "ship.png", []);
    let assets = root.path().join("assets");
    std::os::unix::fs::symlink(outside.path(), &assets).unwrap();
    for mode in [AssetScanMode::Discover, AssetScanMode::ReadOnly] {
        assert!(matches!(
            scan(root.path(), mode),
            Err(AssetScanError::InvalidEntry { path, .. }) if path.ends_with("assets")
        ));
    }
    assert!(!outside.path().join("ship.png.meta").exists());
}
