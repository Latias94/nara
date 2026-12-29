use std::{collections::BTreeMap, error::Error as _, fs, io::ErrorKind, path::Path};

use nara_core::{AssetId, DocumentId, EntityUuid, ProjectWorkspaceLayout, vfs::VfsPath};
use nara_editor_core::{
    AssetKind, DocumentWorkspace, EditorCommand, EditorDocument, EditorError, EditorProject,
    EditorRegistry, EditorSession, ProjectError, SelectionMode,
};
use nara_reflect::{
    ComponentFieldId, ComponentFieldPath, ComponentFieldSchema, ComponentSchema,
    ComponentSchemaCatalog, ComponentSchemaVersion, ComponentTypeId, ComponentValue,
    ComponentValueKind,
};
use nara_scene::authoring::{
    PrefabInstance, RawRon, SceneAssetRecord, SceneComponent, SceneDocument, SceneDocumentError,
    SceneEntity, builtin_component_schemas, prefab::PrefabError,
};

fn project() -> tempfile::TempDir {
    let project = tempfile::tempdir().unwrap();
    fs::write(
        project.path().join("nara.toml"),
        "[project]\nname = 'Test'\nversion = '0.1.0'\n",
    )
    .unwrap();
    fs::create_dir(project.path().join("assets")).unwrap();
    project
}

#[test]
fn relative_document_path_accepts_missing_leaves_and_rejects_escapes() {
    let directory = project();
    let assets = directory.path().join("assets");
    fs::create_dir(assets.join("Scenes")).unwrap();
    let editor = EditorProject::open(directory.path()).unwrap();
    let missing = assets.join("Scenes").join("New.scene.ron");
    assert_eq!(
        editor.relative_document_path(&missing).unwrap().as_str(),
        "Scenes/New.scene.ron"
    );
    assert!(
        editor
            .relative_document_path(&assets.join("..").join("other.scene.ron"))
            .is_err()
    );
    assert!(
        editor
            .relative_document_path(&directory.path().join("assets2/other.scene.ron"))
            .is_err()
    );
    #[cfg(windows)]
    {
        let ordinary = directory
            .path()
            .join("ASSETS")
            .join("Scenes")
            .join("New.scene.ron");
        let verbatim = assets
            .canonicalize()
            .unwrap()
            .join("Scenes")
            .join("New.scene.ron");
        for path in [&ordinary, &verbatim] {
            assert_eq!(
                editor.relative_document_path(path).unwrap().as_str(),
                "Scenes/New.scene.ron"
            );
        }
    }
}

#[test]
fn relative_document_path_rejects_even_an_in_root_directory_link() {
    let directory = project();
    let assets = directory.path().join("assets");
    let real = assets.join("real");
    let link = assets.join("alias");
    fs::create_dir(&real).unwrap();
    let mut editor = EditorProject::open(directory.path()).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&real, &link).unwrap();
    #[cfg(windows)]
    {
        let status = std::process::Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .arg(&link)
            .arg(&real)
            .output()
            .unwrap();
        assert!(status.status.success(), "{status:?}");
    }
    assert!(
        editor
            .relative_document_path(&real.join("New.scene.ron"))
            .is_ok()
    );
    assert!(
        editor
            .relative_document_path(&link.join("New.scene.ron"))
            .is_err()
    );
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    {
        let mut session = EditorSession::new(
            EditorDocument::new(document(1)).unwrap(),
            EditorRegistry::default(),
        );
        assert!(matches!(
            editor.save_new_scene(&mut session, &link.join("New.scene.ron")),
            Err(ProjectError::Io(error)) if error.kind() == ErrorKind::InvalidInput
        ));
        assert!(session.document().path().is_none());
        let mut workspace = DocumentWorkspace::new();
        let tab = workspace.open_scene(session).unwrap();
        let path = VfsPath::new("alias/New.scene.ron").unwrap();
        assert!(matches!(
            workspace.save_new_scene(&mut editor, tab, &path, 0),
            Err(ProjectError::Io(error)) if error.kind() == ErrorKind::InvalidInput
        ));
        assert!(editor.assets().entries().is_empty());
        assert_eq!(fs::read_dir(&real).unwrap().count(), 0);
    }
}

fn document(index: u64) -> SceneDocument {
    let mut document = SceneDocument::new(
        format!("ad25c4d9-7626-4a99-adeb-{index:012x}")
            .parse::<DocumentId>()
            .unwrap(),
    );
    document.entities.push(SceneEntity::new(
        format!("c1dd808f-dda4-42fb-b4a6-{index:012x}")
            .parse::<EntityUuid>()
            .unwrap(),
        "Root",
    ));
    document
}

fn sidecar(path: &Path, asset: AssetId, importer: &str) {
    let meta = path.with_file_name(format!(
        "{}.meta",
        path.file_name().unwrap().to_str().unwrap()
    ));
    fs::write(
        meta,
        format!("AssetMeta(id: \"{asset}\", importer: \"{importer}\", settings: ())"),
    )
    .unwrap();
}

fn assert_external_conflict(result: Result<(), EditorError>, expected: &Path) {
    let error = result.expect_err("an external edit should block this save");
    assert!(
        matches!(&error, EditorError::ExternalModification(path) if path == expected),
        "{error}"
    );
}

#[test]
fn dirty_tab_reload_preserves_the_save_baseline_and_external_bytes() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("scene.scene.ron");
    let mut external = document(1);
    let entity = external.entities[0].id;
    external.write(&path).unwrap();

    let mut workspace = DocumentWorkspace::new();
    let tab = workspace
        .open_scene(EditorSession::new(
            EditorDocument::open(&path).unwrap(),
            EditorRegistry::default(),
        ))
        .unwrap();
    workspace
        .open_scene(EditorSession::new(
            EditorDocument::new(document(2)).unwrap(),
            EditorRegistry::default(),
        ))
        .unwrap();
    workspace
        .apply(
            tab,
            EditorCommand::Rename {
                entity,
                name: "Local edit".into(),
            },
        )
        .unwrap();
    let local_revision = workspace.session(tab).unwrap().revision();

    external.entities[0].name = "External edit".into();
    external.write(&path).unwrap();
    let bytes = fs::read(&path).unwrap();
    let reload = workspace.reload_document(tab);
    let save = workspace.save(tab);
    assert_eq!(
        fs::read(&path).unwrap(),
        bytes,
        "save overwrote the external edit"
    );
    assert_external_conflict(reload.map(|_| ()), &path);
    assert_external_conflict(save, &path);
    let local = workspace.session(tab).unwrap();
    assert_eq!(local.revision(), local_revision);
    assert_eq!(local.document().scene().entities[0].name, "Local edit");
    assert!(local.is_dirty());
    assert!(workspace.accept_disk_version(tab).unwrap());
    let local = workspace.session(tab).unwrap();
    assert_eq!(local.document().scene(), &external);
    assert!(!local.is_dirty());
    assert!(workspace.undo(tab).unwrap());
    assert_eq!(
        workspace.session(tab).unwrap().document().scene().entities[0].name,
        "Local edit"
    );
    assert_eq!(fs::read(&path).unwrap(), bytes);
}

#[test]
fn mixed_case_authoring_suffixes_open_and_save_with_the_correct_wrappers() {
    let directory = project();
    let assets = directory.path().join("assets");
    let scene = VfsPath::new("game.SCENE.RON").unwrap();
    let prefab = VfsPath::new("piece.PrEfAb.RoN").unwrap();
    assert_eq!(AssetKind::of(&scene), AssetKind::Scene);
    assert_eq!(AssetKind::of(&prefab), AssetKind::Prefab);
    assert_eq!(
        AssetKind::of(&VfsPath::new("albedo.KTX2").unwrap()),
        AssetKind::Image
    );
    document(1).write(assets.join(scene.as_str())).unwrap();
    document(2).write(assets.join(prefab.as_str())).unwrap();
    let mut project = EditorProject::open(directory.path()).unwrap();
    project.set_entry_scene(Some(scene.clone())).unwrap();
    assert_eq!(project.entry_scene(), Some(&scene));
    for (path, wrapper) in [(scene, "Scene("), (prefab, "Prefab(")] {
        let id = project.asset_reference(&path).unwrap().id;
        let mut session = EditorSession::new(
            project.open_document(&path).unwrap(),
            EditorRegistry::default(),
        );
        let destination = project
            .document_save_path(id, session.document().scene().id)
            .unwrap();
        session.save_as(&destination).unwrap();
        assert!(
            fs::read_to_string(destination)
                .unwrap()
                .starts_with(wrapper)
        );
    }
}

fn write_editor_state(root: &Path, contents: impl AsRef<[u8]>) -> std::path::PathBuf {
    let path = ProjectWorkspaceLayout::new(root).editor_state();
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, contents).unwrap();
    path
}

#[test]
fn entry_scene_rewrites_preserve_raw_plugin_settings() {
    let directory = project();
    let scene = VfsPath::new("available.scene.ron").unwrap();
    document(1)
        .write(directory.path().join("assets").join(scene.as_str()))
        .unwrap();
    let tool = "Tool(\n    // Keep authored syntax.\n    mode: Experimental(Some(0xFE)),\n    presets: {\"a\": Vec3(1.0, 2.0, 3.0)},\n)";
    write_editor_state(
        directory.path(),
        format!("(plugins: {{\"vendor.tool\": {tool}, \"vendor.other\": ()}})"),
    );
    let mut project = EditorProject::open(directory.path()).unwrap();
    assert_eq!(project.plugin_settings_ron("vendor.tool"), Some(tool));
    project.set_entry_scene(Some(scene.clone())).unwrap();
    assert!(!directory.path().join(".nara.ron").exists());
    let mut reopened = EditorProject::open(directory.path()).unwrap();
    assert_eq!(reopened.entry_scene(), Some(&scene));
    assert_eq!(reopened.plugin_settings_ron("vendor.tool"), Some(tool));
    assert_eq!(reopened.plugin_settings_ron("vendor.other"), Some("()"));

    let replacement = "Tool(mode: Experimental(Some(0xCAFE)))";
    reopened
        .set_plugin_settings_ron("vendor.other", Some(replacement))
        .unwrap();
    project.set_entry_scene(None).unwrap();
    assert_eq!(
        project.plugin_settings_ron("vendor.other"),
        Some(replacement)
    );
    project
        .set_plugin_settings_ron("vendor.other", None)
        .unwrap();
    let reopened = EditorProject::open(directory.path()).unwrap();
    assert!(reopened.entry_scene().is_none());
    assert_eq!(reopened.plugin_settings_ron("vendor.tool"), Some(tool));
    assert_eq!(reopened.plugin_settings_ron("vendor.other"), None);
}

#[test]
fn legacy_root_nara_ron_is_ignored_without_fallback() {
    let directory = project();
    let scene = VfsPath::new("available.scene.ron").unwrap();
    document(1)
        .write(directory.path().join("assets").join(scene.as_str()))
        .unwrap();
    fs::write(
        directory.path().join(".nara.ron"),
        r#"(scene: Some("available.scene.ron"), plugins: {"vendor.legacy": ()})"#,
    )
    .unwrap();
    let project = EditorProject::open(directory.path()).unwrap();
    assert_eq!(project.entry_scene(), None);
    assert_eq!(project.plugin_settings_ron("vendor.legacy"), None);
}

#[test]
fn editor_settings_reject_unknown_fields_and_invalid_plugin_keys() {
    let directory = project();
    for invalid in [
        r#"(scnee: "game.scene.ron", plugins: {"vendor.tool": ()})"#,
        r#"(plugins: {"": ()})"#,
        r#"(plugins: {"vendor tool": ()})"#,
        r#"(plugins: {"vendor\n.tool": ()})"#,
    ] {
        write_editor_state(directory.path(), invalid);
        assert!(matches!(
            EditorProject::open(directory.path()),
            Err(ProjectError::Settings(_))
        ));
    }
}

#[test]
fn oversized_ron_recursion_does_not_replace_editor_settings() {
    let directory = project();
    let original = r#"(plugins: {"vendor.tool": (limit: 12)})"#;
    let path = write_editor_state(directory.path(), original);
    let mut project = EditorProject::open(directory.path()).unwrap();
    let nested = format!("{}0{}", "[".repeat(64), "]".repeat(64));
    assert!(ron::value::RawValue::from_ron(&nested).is_ok());

    let error = project
        .set_plugin_settings_ron("vendor.tool", Some(&nested))
        .unwrap_err();
    assert!(matches!(
        error,
        ProjectError::Settings(ron::error::SpannedError {
            code: ron::Error::ExceededRecursionLimit,
            ..
        })
    ));
    assert_eq!(fs::read_to_string(path).unwrap(), original);
    assert_eq!(
        project.plugin_settings_ron("vendor.tool"),
        Some("(limit: 12)")
    );
    assert!(EditorProject::open(directory.path()).is_ok());
}

#[test]
fn duplicate_editor_plugin_ids_are_rejected_by_name() {
    let directory = project();
    write_editor_state(
        directory.path(),
        r#"(plugins: {"vendor.tool": (), "vendor.tool": (enabled: true)})"#,
    );

    let Err(error @ ProjectError::Settings(_)) = EditorProject::open(directory.path()) else {
        panic!("duplicate plugin IDs should fail to load");
    };
    assert!(
        error
            .to_string()
            .contains(r#"duplicate plugin ID "vendor.tool""#)
    );
}

#[test]
fn implicit_some_survives_entry_scene_and_plugin_setting_rewrites() {
    #[derive(serde::Deserialize)]
    struct PluginSettings {
        plugins: BTreeMap<String, ToolSettings>,
    }

    #[derive(serde::Deserialize)]
    struct ToolSettings {
        limit: Option<u32>,
    }

    let directory = project();
    let scene = VfsPath::new("available.scene.ron").unwrap();
    document(1)
        .write(directory.path().join("assets").join(scene.as_str()))
        .unwrap();
    let tool = "(limit: 12)";
    let path = write_editor_state(
        directory.path(),
        format!("#![enable(implicit_some)]\n(plugins: {{\"vendor.tool\": {tool}}})"),
    );
    let read_plugins = || {
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.starts_with("#![enable(implicit_some)]"));
        ron::from_str::<PluginSettings>(&text).unwrap().plugins
    };

    let mut project = EditorProject::open(directory.path()).unwrap();
    project.set_entry_scene(Some(scene.clone())).unwrap();
    assert_eq!(read_plugins()["vendor.tool"].limit, Some(12));

    let second = "(limit: 24)";
    project
        .set_plugin_settings_ron("vendor.other", Some(second))
        .unwrap();
    let plugins = read_plugins();
    assert_eq!(plugins["vendor.tool"].limit, Some(12));
    assert_eq!(plugins["vendor.other"].limit, Some(24));
    let reopened = EditorProject::open(directory.path()).unwrap();
    assert_eq!(reopened.entry_scene(), Some(&scene));
    assert_eq!(reopened.plugin_settings_ron("vendor.tool"), Some(tool));
    assert_eq!(reopened.plugin_settings_ron("vendor.other"), Some(second));
}

#[test]
fn a_configured_entry_id_must_resolve_to_a_scene() {
    let directory = project();
    let assets = directory.path().join("assets");
    let scene = assets.join("available.scene.ron");
    document(1).write(&scene).unwrap();
    document(2).write(assets.join("piece.PREFAB.RON")).unwrap();
    fs::write(assets.join("image.png"), []).unwrap();
    let misclassified = assets.join("marks.scene.ron");
    document(3).write(&misclassified).unwrap();
    sidecar(
        &misclassified,
        "01951a29-2e18-7000-9000-000000000003".parse().unwrap(),
        "nara.prefab",
    );
    let project = EditorProject::open(directory.path()).unwrap();
    for asset in ["piece.PREFAB.RON", "image.png", "marks.scene.ron"] {
        let path = VfsPath::new(asset).unwrap();
        let id = project.asset_reference(&path).unwrap().id;
        write_editor_state(
            directory.path(),
            format!("(scene: Some(\"available.scene.ron\"), scene_id: Some(\"{id}\"))"),
        );
        assert!(matches!(
            EditorProject::open(directory.path()),
            Err(ProjectError::InvalidEntryScene(invalid)) if invalid == id
        ));
    }
}

#[test]
fn project_ignore_applies_to_discovery_rescans_prefab_validation_and_moves() {
    let directory = project();
    let root = directory.path();
    fs::write(
        root.join("nara.toml"),
        "[project]\nname = 'Test'\nversion = '0.1.0'\n[paths]\nignore = ['assets/ignored/**']\n",
    )
    .unwrap();
    let assets = root.join("assets");
    let ignored = assets.join("ignored");
    fs::create_dir(&ignored).unwrap();
    fs::write(ignored.join("loose.png"), []).unwrap();

    let scene_id = "01951a29-2e18-7000-9000-000000000001".parse().unwrap();
    let prefab_id = "01951a29-2e18-7000-9000-000000000002".parse().unwrap();
    let ignored_id = "01951a29-2e18-7000-9000-000000000003".parse().unwrap();
    let scene = document(1);
    let prefab = document(2);
    let original = assets.join("first.scene.ron");
    let prefab_path = assets.join("piece.prefab.ron");
    let invalid = ignored.join("invalid.scene.ron");
    scene.write(&original).unwrap();
    sidecar(&original, scene_id, "nara.scene");
    prefab.write(&prefab_path).unwrap();
    sidecar(&prefab_path, prefab_id, "nara.prefab");
    fs::write(&invalid, "invalid scene").unwrap();
    sidecar(&invalid, ignored_id, "nara.scene");

    let assert_inventory = |project: &EditorProject| {
        let database = project.asset_database();
        assert_eq!(database.records().count(), 2);
        assert!(database.record_for_stable_id(scene_id).is_some());
        assert!(database.record_for_stable_id(prefab_id).is_some());
        assert!(database.record_for_stable_id(ignored_id).is_none());
        assert!(!ignored.join("loose.png.meta").exists());
    };
    let mut project = EditorProject::open(root).unwrap();
    assert_inventory(&project);
    project.refresh_assets().unwrap();
    assert_inventory(&project);
    project.rescan_assets().unwrap();
    assert_inventory(&project);
    let mut edited = prefab.clone();
    edited.entities[0].name = "Edited prefab".into();
    project
        .write_prefab(
            prefab_id,
            &edited,
            &BTreeMap::from([(prefab_id, prefab)]),
            &ComponentSchemaCatalog::default(),
        )
        .unwrap();
    assert_eq!(SceneDocument::read(prefab_path).unwrap(), edited);

    let moved = assets.join("moved.scene.ron");
    fs::rename(&original, &moved).unwrap();
    fs::rename(
        assets.join("first.scene.ron.meta"),
        assets.join("moved.scene.ron.meta"),
    )
    .unwrap();
    let ignored_duplicate = ignored.join("duplicate.scene.ron");
    scene.write(&ignored_duplicate).unwrap();
    sidecar(&ignored_duplicate, scene_id, "nara.scene");
    assert_eq!(
        project.document_save_path(scene_id, scene.id).unwrap(),
        moved.canonicalize().unwrap()
    );
    assert_inventory(&project);
    assert_eq!(fs::read_to_string(invalid).unwrap(), "invalid scene");
}

#[test]
fn saving_a_moved_document_resolves_its_sidecar_again() {
    let directory = project();
    let assets = directory.path().join("assets");
    let path = VfsPath::new("first.scene.ron").unwrap();
    let original = assets.join(path.as_str());
    fs::create_dir(assets.join("archive")).unwrap();
    let renamed = assets.join("archive/moved.SCENE.RON");
    document(1).write(&original).unwrap();
    let stale_path = VfsPath::new("archive/MOVED.scene.ron").unwrap();
    let stale = assets.join(stale_path.as_str());
    document(4).write(&stale).unwrap();
    let mut project = EditorProject::open(directory.path()).unwrap();
    let id = project.asset_reference(&path).unwrap().id;
    let stale_id = project.asset_reference(&stale_path).unwrap().id;
    project.set_entry_scene(Some(path.clone())).unwrap();
    let loaded = project.open_document(&path).unwrap();
    let mut session = EditorSession::new(loaded, EditorRegistry::default());

    fs::remove_file(&stale).unwrap();
    fs::remove_file(assets.join("archive/MOVED.scene.ron.meta")).unwrap();
    fs::rename(&original, &renamed).unwrap();
    fs::rename(
        assets.join("first.scene.ron.meta"),
        assets.join("archive/moved.SCENE.RON.meta"),
    )
    .unwrap();
    document(2).write(&original).unwrap();
    let malformed = assets.join("unrelated.scene.ron");
    document(3).write(&malformed).unwrap();
    let unrelated_meta = assets.join("unrelated.scene.ron.meta");
    fs::write(&unrelated_meta, "malformed meta").unwrap();
    fs::write(assets.join("unrelated.png"), []).unwrap();
    let other = fs::read(&original).unwrap();
    let entity = session.document().scene().entities[0].id;
    session
        .apply(EditorCommand::Rename {
            entity,
            name: "Edited".into(),
        })
        .unwrap();
    let destination = project
        .document_save_path(id, session.document().scene().id)
        .unwrap();
    let mut saved = session.snapshot_for_background().unwrap();
    saved.save_as(&destination).unwrap();
    assert_eq!(saved.document().path(), Some(destination.as_path()));
    saved.save().unwrap();
    assert_eq!(
        SceneDocument::read(renamed).unwrap().entities[0].name,
        "Edited"
    );
    assert_eq!(fs::read(original).unwrap(), other);
    assert_eq!(
        fs::read_to_string(&unrelated_meta).unwrap(),
        "malformed meta"
    );
    assert!(!assets.join("unrelated.png.meta").exists());
    assert!(!assets.join("first.scene.ron.meta").exists());
    assert!(
        project
            .asset_database()
            .record_for_stable_id(stale_id)
            .is_none()
    );
    assert_eq!(
        project.entry_scene().map(VfsPath::as_str),
        Some("archive/moved.SCENE.RON")
    );
    assert!(
        project
            .asset_database()
            .record_for_stable_id(id)
            .and_then(|record| record.meta())
            .is_some()
    );
    fs::remove_file(unrelated_meta).unwrap();
    let reopened = EditorProject::open(directory.path()).unwrap();
    assert_eq!(
        reopened.entry_scene().map(VfsPath::as_str),
        Some("archive/moved.SCENE.RON")
    );
}

#[test]
fn a_replaced_document_with_the_same_sidecar_is_rejected_before_save() {
    let directory = project();
    let path = VfsPath::new("first.scene.ron").unwrap();
    let native = directory.path().join("assets").join(path.as_str());
    let original = document(1);
    original.write(&native).unwrap();
    let mut project = EditorProject::open(directory.path()).unwrap();
    let id = project.asset_reference(&path).unwrap().id;
    document(2).write(&native).unwrap();
    assert!(matches!(
        project.document_save_path(id, original.id),
        Err(ProjectError::DocumentChanged(found)) if found == original.id
    ));
    assert_eq!(SceneDocument::read(native).unwrap(), document(2));
}

#[test]
fn same_id_external_edits_block_in_place_and_background_saves() {
    let directory = project();
    let path = VfsPath::new("first.scene.ron").unwrap();
    let native = directory.path().join("assets").join(path.as_str());
    let original = document(1);
    original.write(&native).unwrap();
    let mut project = EditorProject::open(directory.path()).unwrap();
    let asset = project.asset_reference(&path).unwrap();
    let mut session = EditorSession::new(
        project.open_document(&path).unwrap(),
        EditorRegistry::default(),
    );
    session
        .apply(EditorCommand::Rename {
            entity: original.entities[0].id,
            name: "Local edit".into(),
        })
        .unwrap();

    let external = format!(
        "{}\n// External comment\n",
        fs::read_to_string(&native).unwrap()
    );
    fs::write(&native, &external).unwrap();
    assert_eq!(SceneDocument::read(&native).unwrap(), original);
    let destination = project.document_save_path(asset.id, original.id).unwrap();
    assert_external_conflict(session.save(), &destination);
    assert_eq!(fs::read(&native).unwrap(), external.as_bytes());
    assert!(session.is_dirty());

    let mut saved = session.snapshot_for_background().unwrap();
    assert_external_conflict(saved.save_as(&destination), &destination);
    assert_eq!(fs::read(&native).unwrap(), external.as_bytes());
    assert!(saved.is_dirty());

    let occupied = native.with_file_name("other.scene.ron");
    fs::write(&occupied, [0xff]).unwrap();
    assert_external_conflict(saved.save_as(&occupied), &occupied);
    assert_eq!(fs::read(&occupied).unwrap(), [0xff]);
    assert_eq!(saved.document().path(), Some(destination.as_path()));
}

#[test]
fn save_refuses_to_recreate_a_deleted_file_and_save_as_can_choose_a_new_path() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("old.scene.ron");
    document(1).write(&path).unwrap();
    let mut session = EditorSession::new(
        EditorDocument::open(&path).unwrap(),
        EditorRegistry::default(),
    );
    fs::remove_file(&path).unwrap();

    assert!(matches!(
        session.save(),
        Err(EditorError::Scene(SceneDocumentError::Io { path: missing, source }))
            if missing == path && source.kind() == ErrorKind::NotFound
    ));
    assert!(session.save_as(&path).is_err());
    fs::create_dir(directory.path().join("nested")).unwrap();
    let mut assert_missing_alias = |alias: std::path::PathBuf| {
        assert_ne!(alias, path);
        assert!(matches!(
            session.save_as(&alias),
            Err(EditorError::Scene(SceneDocumentError::Io { path: missing, source }))
                if missing == alias && source.kind() == ErrorKind::NotFound
        ));
    };
    assert_missing_alias(directory.path().join("nested/../old.scene.ron"));
    #[cfg(windows)]
    assert_missing_alias(directory.path().join("OLD.SCENE.RON"));
    #[cfg(windows)]
    assert!(
        session
            .save_as(directory.path().join("old.scene.ron."))
            .is_err()
    );
    assert!(!path.exists());
    assert_eq!(session.document().path(), Some(path.as_path()));

    let new_path = directory.path().join("new.prefab.ron");
    session.save_as(&new_path).unwrap();
    assert_eq!(session.document().path(), Some(new_path.as_path()));
    assert!(
        fs::read_to_string(&new_path)
            .unwrap()
            .starts_with("Prefab(")
    );
    session.save().unwrap();
}

#[test]
fn save_as_requires_a_vacant_target_for_an_unsaved_document() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("occupied.scene.ron");
    let scene = document(1);
    scene.write(&path).unwrap();
    let written = fs::read(&path).unwrap();
    let mut session = EditorSession::new(
        EditorDocument::new(scene).unwrap(),
        EditorRegistry::default(),
    );

    assert_external_conflict(session.save_as(&path), &path);
    assert_eq!(fs::read(&path).unwrap(), written);
    assert!(session.document().path().is_none() && session.is_dirty());

    fs::remove_file(&path).unwrap();
    session.save_as(&path).unwrap();
    session.save().unwrap();
    assert!(!session.is_dirty());
}

#[cfg(unix)]
#[test]
fn save_as_preserves_a_dangling_symlink() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("dangling.scene.ron");
    let missing = directory.path().join("missing.scene.ron");
    std::os::unix::fs::symlink(&missing, &path).unwrap();
    let mut session = EditorSession::new(
        EditorDocument::new(document(1)).unwrap(),
        EditorRegistry::default(),
    );

    assert_external_conflict(session.save_as(&path), &path);
    assert_eq!(fs::read_link(&path).unwrap(), missing);
    assert!(!missing.exists());
}

#[test]
fn an_oversized_external_document_blocks_save_as_a_conflict() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("scene.scene.ron");
    document(1).write(&path).unwrap();
    let mut session = EditorSession::new(
        EditorDocument::open(&path).unwrap(),
        EditorRegistry::default(),
    );
    let oversized = 64 * 1024 * 1024 + 1;
    fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .unwrap()
        .set_len(oversized)
        .unwrap();

    assert_external_conflict(session.save(), &path);
    assert_eq!(fs::metadata(&path).unwrap().len(), oversized);
}

#[test]
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
fn a_new_scene_cannot_take_an_existing_sidecar() {
    let directory = project();
    let assets = directory.path().join("assets");
    let native = assets.join("new.SCENE.RON");
    let sidecar = assets.join("new.SCENE.RON.meta");
    let mut project = EditorProject::open(directory.path()).unwrap();
    let mut session = EditorSession::new(
        nara_editor_core::EditorDocument::new(document(1)).unwrap(),
        EditorRegistry::default(),
    );
    fs::write(&sidecar, "another writer's sidecar").unwrap();
    assert!(matches!(
        project.save_new_scene(&mut session, &native),
        Err(ProjectError::DocumentExists(path)) if path.ends_with("new.SCENE.RON.meta")
    ));
    assert!(!native.exists());
    assert_eq!(
        fs::read_to_string(sidecar).unwrap(),
        "another writer's sidecar"
    );
    assert!(session.document().path().is_none() && session.is_dirty());
    assert!(project.assets().entries().is_empty());
}

#[test]
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
fn new_scene_can_reuse_the_name_of_a_deleted_asset_with_different_case() {
    let directory = project();
    let assets = directory.path().join("assets");
    let path = VfsPath::new("Level.scene.ron").unwrap();
    let old_path = assets.join(path.as_str());
    document(1).write(&old_path).unwrap();
    let mut project = EditorProject::open(directory.path()).unwrap();
    let old_id = project.asset_reference(&path).unwrap().id;
    fs::remove_file(&old_path).unwrap();
    fs::remove_file(assets.join("Level.scene.ron.meta")).unwrap();

    let path = VfsPath::new("level.scene.ron").unwrap();
    let destination = assets.join(path.as_str());
    let scene = document(2);
    let mut session = EditorSession::new(
        nara_editor_core::EditorDocument::new(scene.clone()).unwrap(),
        EditorRegistry::default(),
    );
    let new_id = project.save_new_scene(&mut session, &destination).unwrap();
    assert_ne!(new_id, old_id);
    assert_eq!(project.asset_reference(&path).unwrap().id, new_id);
    assert!(
        project
            .asset_database()
            .record_for_stable_id(old_id)
            .is_none()
    );
    assert_eq!(SceneDocument::read(&destination).unwrap(), scene);
    assert!(!session.is_dirty());

    let written = fs::read(&destination).unwrap();
    let saved_path = destination.canonicalize().unwrap();
    let mut external = scene;
    external.entities[0].name = "External edit".into();
    external.write(&destination).unwrap();
    let external_bytes = fs::read(&destination).unwrap();
    assert_external_conflict(session.save(), &saved_path);
    assert_eq!(fs::read(&destination).unwrap(), external_bytes);

    fs::write(&destination, written).unwrap();
    session.save().unwrap();
}

#[test]
#[cfg(any(target_os = "linux", target_os = "macos", windows))]
fn save_new_records_the_published_bytes_as_the_baseline() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("new.scene.ron");
    let mut session = EditorSession::new(
        EditorDocument::new(document(1)).unwrap(),
        EditorRegistry::default(),
    );
    session.save_new(&path).unwrap();
    let written = fs::read(&path).unwrap();
    let external = [written.as_slice(), b"\n// External comment\n"].concat();
    fs::write(&path, &external).unwrap();
    assert_external_conflict(session.save(), &path);
    assert_eq!(fs::read(&path).unwrap(), external);

    fs::write(&path, &written).unwrap();
    session.save().unwrap();
}

#[test]
fn external_scene_write_is_undoable_and_preserves_existing_history() {
    let directory = project();
    let path = VfsPath::new("scene.scene.ron").unwrap();
    let native = directory.path().join("assets").join(path.as_str());
    let mut scene = document(1);
    let entity = scene.entities[0].id;
    scene.write(&native).unwrap();
    let project = EditorProject::open(directory.path()).unwrap();
    let id = project.asset_reference(&path).unwrap().id;
    let mut session = EditorSession::new(
        project.open_document(&path).unwrap(),
        EditorRegistry::default(),
    );
    session
        .selection_mut()
        .select(entity, SelectionMode::Replace, &[entity]);
    session
        .apply(EditorCommand::Rename {
            entity,
            name: "Saved edit".into(),
        })
        .unwrap();
    session.save().unwrap();
    session
        .apply(EditorCommand::Rename {
            entity,
            name: "Redo edit".into(),
        })
        .unwrap();
    session.undo().unwrap();
    assert!(!session.is_dirty());

    scene.entities[0].name = "External edit".into();
    scene.write(&native).unwrap();
    let disk = project.reload_document(id, &[]).unwrap();
    assert!(session.reload_sources(Some(disk), BTreeMap::new()).unwrap());
    assert_eq!(session.document().scene(), &scene);
    assert_eq!(session.selection().entities(), &[entity]);
    assert!(!session.is_dirty());
    session.save().unwrap();
    assert!(session.can_undo() && session.can_redo());
    session.redo().unwrap();
    assert_eq!(session.document().scene().entities[0].name, "Redo edit");
    session.undo().unwrap();
    assert_eq!(session.document().scene(), &scene);
    session.undo().unwrap();
    assert_eq!(session.document().scene().entities[0].name, "Saved edit");
    session.undo().unwrap();
    assert_eq!(session.document().scene().entities[0].name, "Root");
}

#[test]
fn byte_only_reload_refreshes_the_baseline_and_allows_repeated_saves() {
    let directory = project();
    let path = VfsPath::new("scene.scene.ron").unwrap();
    let native = directory.path().join("assets").join(path.as_str());
    let scene = document(1);
    let entity = scene.entities[0].id;
    scene.write(&native).unwrap();
    let project = EditorProject::open(directory.path()).unwrap();
    let id = project.asset_reference(&path).unwrap().id;
    let mut session = EditorSession::new(
        project.open_document(&path).unwrap(),
        EditorRegistry::default(),
    );

    let external = format!(
        "{}\n// External comment\n",
        fs::read_to_string(&native).unwrap()
    );
    fs::write(&native, external).unwrap();
    let disk = project.reload_document(id, &[]).unwrap();
    assert!(session.reload_sources(Some(disk), BTreeMap::new()).unwrap());
    assert_eq!(session.document().scene(), &scene);
    assert!(!session.can_undo() && !session.is_dirty());
    for name in ["First edit", "Second edit"] {
        session
            .apply(EditorCommand::Rename {
                entity,
                name: name.into(),
            })
            .unwrap();
        session.save().unwrap();
        assert_eq!(SceneDocument::read(&native).unwrap().entities[0].name, name);
        assert!(!session.is_dirty());
    }
}

#[test]
fn failed_reloads_preserve_the_save_baseline() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("scene.scene.ron");
    let original = document(1);
    original.write(&path).unwrap();
    let written = fs::read(&path).unwrap();
    let mut session = EditorSession::new(
        EditorDocument::open(&path).unwrap(),
        EditorRegistry::default(),
    );
    let mut child = document(2).entities.pop().unwrap();
    child.parent = Some(original.entities[0].id);
    session.apply(EditorCommand::Create(child)).unwrap();
    assert!(session.undo().unwrap());
    assert!(!session.is_dirty());

    document(2).write(&path).unwrap();
    let disk = EditorDocument::open(&path).unwrap();
    assert!(matches!(
        session.reload_sources(Some(disk), BTreeMap::new()),
        Err(EditorError::ReloadedDocumentId)
    ));
    assert_external_conflict(session.save(), &path);

    SceneDocument::new(original.id).write(&path).unwrap();
    let disk = EditorDocument::open(&path).unwrap();
    assert!(matches!(
        session.reload_sources(Some(disk), BTreeMap::new()),
        Err(EditorError::ReloadHistoryConflict(_))
    ));
    assert_external_conflict(session.save(), &path);
    assert_eq!(session.document().scene(), &original);
    assert!(session.can_redo());

    fs::write(&path, written).unwrap();
    session.save().unwrap();
}

#[test]
fn dirty_reload_without_a_disk_path_preserves_the_save_destination() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("scene.scene.ron");
    let original = document(1);
    original.write(&path).unwrap();
    let mut session = EditorSession::new(
        EditorDocument::open(&path).unwrap(),
        EditorRegistry::default(),
    );
    session
        .apply(EditorCommand::Rename {
            entity: original.entities[0].id,
            name: "Local edit".into(),
        })
        .unwrap();
    let pathless = EditorDocument::new(original).unwrap();

    assert!(
        !session
            .reload_sources(Some(pathless), BTreeMap::new())
            .unwrap()
    );
    assert_eq!(session.document().path(), Some(path.as_path()));
    session.save().unwrap();
    assert_eq!(
        SceneDocument::read(path).unwrap().entities[0].name,
        "Local edit"
    );
}

#[test]
fn reload_recognizes_a_moved_scene_without_disturbing_a_dirty_edit_or_gesture() {
    let directory = project();
    let assets = directory.path().join("assets");
    let path = VfsPath::new("original.scene.ron").unwrap();
    let mut scene = document(1);
    let entity = scene.entities[0].id;
    scene.write(assets.join(path.as_str())).unwrap();
    let mut project = EditorProject::open(directory.path()).unwrap();
    let id = project.asset_reference(&path).unwrap().id;
    let mut session = EditorSession::new(
        project.open_document(&path).unwrap(),
        EditorRegistry::default(),
    );
    session
        .apply(EditorCommand::Rename {
            entity,
            name: "Local unsaved".into(),
        })
        .unwrap();
    let gesture = session.begin_gesture().unwrap();
    session
        .apply_gesture(
            &gesture,
            EditorCommand::Rename {
                entity,
                name: "Local gesture".into(),
            },
        )
        .unwrap();

    let renamed = assets.join("moved.scene.ron");
    fs::rename(assets.join(path.as_str()), &renamed).unwrap();
    fs::rename(
        assets.join("original.scene.ron.meta"),
        assets.join("moved.scene.ron.meta"),
    )
    .unwrap();
    project.rescan_assets().unwrap();
    assert!(matches!(
        session.snapshot_for_background(),
        Err(EditorError::GestureActive)
    ));
    let disk = project.reload_document(id, &[]).unwrap();
    assert!(matches!(
        session.reload_sources(Some(disk.clone()), BTreeMap::new()),
        Err(EditorError::GestureActive)
    ));
    assert!(session.owns_gesture(&gesture));
    assert_eq!(session.document().scene().entities[0].name, "Local gesture");
    session.cancel_gesture(&gesture);

    assert!(!session.reload_sources(Some(disk), BTreeMap::new()).unwrap());
    assert_eq!(
        session.document().path(),
        Some(renamed.canonicalize().unwrap().as_path())
    );
    assert_eq!(session.document().scene().entities[0].name, "Local unsaved");
    assert!(session.is_dirty());
    scene.entities[0].name = "External edit".into();
    scene.write(&renamed).unwrap();
    let disk = project.reload_document(id, &[]).unwrap();
    assert!(session.reload_sources(Some(disk), BTreeMap::new()).unwrap());
    assert_eq!(
        session.external_reload_conflict(),
        Some(renamed.canonicalize().unwrap().as_path())
    );
    let external_bytes = fs::read(&renamed).unwrap();
    assert_external_conflict(session.save(), &renamed.canonicalize().unwrap());
    assert_eq!(fs::read(&renamed).unwrap(), external_bytes);
    session.undo().unwrap();
    assert_eq!(session.document().scene().entities[0].name, "Root");
}

#[test]
fn dirty_external_scene_does_not_hold_back_an_independent_prefab_reload() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("scene.scene.ron");
    let asset: AssetId = "9b7b01a2-8b84-4090-b9e7-da9205f92816".parse().unwrap();
    let mut source = document(1);
    let mut mount = document(2).entities.pop().unwrap();
    let instance = mount.id;
    mount.prefab = Some(nara_scene::authoring::PrefabInstance::new(asset));
    source.entities.push(mount);
    source.write(&path).unwrap();
    let mut prefab = document(3);
    let mut child = document(4).entities.pop().unwrap();
    child.parent = Some(prefab.entities[0].id);
    child.name = "Before reload".into();
    prefab.entities.push(child);
    let mut session = EditorSession::new(
        EditorDocument::open(&path).unwrap(),
        EditorRegistry::default(),
    );
    session
        .set_prefabs(BTreeMap::from([(asset, prefab.clone())]))
        .unwrap();
    session
        .apply(EditorCommand::Rename {
            entity: source.entities[0].id,
            name: "Working draft".into(),
        })
        .unwrap();

    source.entities[0].name = "External scene".into();
    source.write(&path).unwrap();
    let original_disk = fs::read(&path).unwrap();
    prefab.entities[1].name = "After reload".into();
    let disk = EditorDocument::open(&path).unwrap();
    assert!(
        session
            .reload_sources(Some(disk.clone()), BTreeMap::from([(asset, prefab)]))
            .unwrap()
    );
    assert_eq!(session.external_reload_conflict(), Some(path.as_path()));
    assert!(!session.reload_sources(Some(disk), BTreeMap::new()).unwrap());
    assert!(session.is_dirty());
    assert_eq!(session.document().scene().entities[0].name, "Working draft");
    assert!(
        session
            .preview_scene()
            .entities
            .iter()
            .any(|row| row.parent == Some(instance) && row.name == "After reload")
    );
    assert_external_conflict(session.save(), &path);
    assert_eq!(fs::read(&path).unwrap(), original_disk);
    assert!(session.undo().unwrap());
    assert_eq!(session.document().scene().entities[0].name, "Root");
}

#[test]
fn editor_discovers_model_importers_on_open_and_refresh() {
    let directory = project();
    let assets = directory.path().join("assets");
    let models = ["ship.glb", "ship.GLTF", "ship.obj", "ship.PLY", "ship.stl"];
    for name in models {
        fs::write(assets.join(name), []).unwrap();
    }
    let mut project = EditorProject::open(directory.path()).unwrap();
    let assert_model_importer = |project: &EditorProject, name: &str| {
        let asset = project
            .asset_reference(&VfsPath::new(name).unwrap())
            .unwrap();
        assert_eq!(
            project.asset_importer(asset.id),
            Some("nara.baozi"),
            "{name}"
        );
    };
    for name in models {
        assert_model_importer(&project, name);
    }
    fs::write(assets.join("new.OBJ"), []).unwrap();
    project.refresh_assets().unwrap();
    assert_model_importer(&project, "new.OBJ");
}

#[test]
fn model_sidecar_repair_reports_the_changed_source_or_sidecar() {
    let directory = project();
    let assets = directory.path().join("assets").canonicalize().unwrap();
    let native = assets.join("ship.gltf");
    let meta = assets.join("ship.gltf.meta");
    fs::write(&native, []).unwrap();
    let id = "01951a29-2e18-7000-9000-000000000001".parse().unwrap();
    sidecar(&native, id, "nara.raw");
    let mut project = EditorProject::open(directory.path()).unwrap();
    let assert_changed = |project: &mut EditorProject, expected: &Path| {
        let error = project.repair_misregistered_model_sidecar(id).unwrap_err();
        assert!(
            matches!(&error, ProjectError::AssetSidecarChanged(path) if path == expected),
            "{error}"
        );
        assert_eq!(project.asset_importer(id), Some("nara.raw"));
    };

    fs::remove_file(&native).unwrap();
    assert_changed(&mut project, &native);
    fs::write(&native, []).unwrap();
    fs::remove_file(&meta).unwrap();
    assert_changed(&mut project, &meta);
    assert!(!meta.exists());

    let oversized = vec![b'x'; 64 * 1024 + 1];
    for corrupt in [b"invalid RON".as_slice(), &[0xff], &oversized] {
        fs::write(&meta, corrupt).unwrap();
        assert_changed(&mut project, &meta);
        assert_eq!(fs::read(&meta).unwrap(), corrupt);
    }

    sidecar(
        &native,
        "01951a29-2e18-7000-9000-000000000002".parse().unwrap(),
        "nara.raw",
    );
    let external = fs::read(&meta).unwrap();
    assert_changed(&mut project, &meta);
    assert_eq!(fs::read(&meta).unwrap(), external);
}

#[test]
fn publishing_a_prefab_never_overwrites_another_identity_at_its_old_path() {
    let directory = project();
    let path = directory.path().join("assets/piece.prefab.ron");
    let source = document(1);
    source.write(&path).unwrap();
    let mut prefab = source.clone();
    prefab.entities[0].name = "Changed".into();
    let id = "01951a29-2e18-7000-9000-000000000001".parse().unwrap();
    sidecar(&path, id, "nara.prefab");
    let project = EditorProject::open(directory.path()).unwrap();
    sidecar(
        &path,
        "01951a29-2e18-7000-9000-000000000002".parse().unwrap(),
        "nara.prefab",
    );
    let expected = BTreeMap::from([(id, source.clone())]);
    assert!(matches!(
        project.write_prefab(id, &prefab, &expected, &ComponentSchemaCatalog::default()),
        Err(ProjectError::MissingPrefab(found)) if found == id,
    ));
    assert_eq!(SceneDocument::read(path).unwrap(), source);
}

#[test]
fn prefab_publish_refuses_a_pending_project_transaction() {
    let directory = project();
    let path = directory.path().join("assets/piece.prefab.ron");
    let id = "01951a29-2e18-7000-9000-000000000001".parse().unwrap();
    let source = document(1);
    source.write(&path).unwrap();
    sidecar(&path, id, "nara.prefab");
    let project = EditorProject::open(directory.path()).unwrap();
    let journal = ProjectWorkspaceLayout::new(directory.path()).save_journal_dir();
    fs::create_dir_all(&journal).unwrap();
    let manifest = journal.join("pending.ron");
    fs::write(&manifest, "pending transaction").unwrap();
    let mut changed = source.clone();
    changed.entities[0].name = "Changed".into();
    let error = project
        .write_prefab(
            id,
            &changed,
            &BTreeMap::from([(id, source.clone())]),
            &ComponentSchemaCatalog::default(),
        )
        .unwrap_err();
    assert!(error.to_string().contains("Pending save needs recovery"));
    assert_eq!(SceneDocument::read(path).unwrap(), source);
    assert_eq!(fs::read_to_string(manifest).unwrap(), "pending transaction");
}

#[test]
fn variant_only_mount_loads_base_and_added_child_on_open_and_reload() {
    use nara_scene::authoring::prefab::PrefabVariant;
    let directory = project();
    let assets = directory.path().join("assets");
    let [base, nested, variant] = [1, 2, 3].map(|i| {
        format!("01951a29-2e18-7000-9000-{i:012x}")
            .parse::<AssetId>()
            .unwrap()
    });
    let add_ref = |doc: &mut SceneDocument, name: &str, id| {
        doc.assets.insert(
            name.into(),
            SceneAssetRecord {
                id,
                hint: VfsPath::new(format!("{name}.prefab.ron")).unwrap(),
            },
        );
    };
    let mut parent = document(1);
    let mut child = document(2);
    let mut derived = document(3);
    let mut mount = derived.entities.pop().unwrap();
    mount.parent = Some(parent.entities[0].id);
    mount.prefab = Some(PrefabInstance::new(nested));
    let mut edits = PrefabVariant::new(base);
    edits.added_children.push(mount);
    derived.variant = Some(edits);
    add_ref(&mut derived, "base", base);
    add_ref(&mut derived, "nested", nested);
    for (name, id, doc) in [
        ("base", base, &parent),
        ("nested", nested, &child),
        ("variant", variant, &derived),
    ] {
        let path = assets.join(format!("{name}.prefab.ron"));
        doc.write(&path).unwrap();
        sidecar(&path, id, "nara.prefab");
    }
    let mut scene = document(4);
    add_ref(&mut scene, "variant", variant);
    scene.entities[0].prefab = Some(PrefabInstance::new(variant));
    scene.write(assets.join("main.scene.ron")).unwrap();
    let project = EditorProject::open(directory.path()).unwrap();
    let doc = project
        .open_document(&VfsPath::new("main.scene.ron").unwrap())
        .unwrap();
    let opened = project.load_prefabs(doc.scene(), &[]).unwrap();
    assert_eq!(
        opened,
        BTreeMap::from([
            (base, parent.clone()),
            (nested, child.clone()),
            (variant, derived.clone())
        ])
    );
    let mut session = EditorSession::new(doc, EditorRegistry::default());
    session.set_prefabs(opened.clone()).unwrap();
    assert_eq!(session.preview_scene().entities.len(), 2);
    let mut changed = parent.clone();
    changed.entities[0].id = EntityUuid::try_random().unwrap();
    assert!(matches!(
        project.write_prefab(base, &changed, &opened, &ComponentSchemaCatalog::default()),
        Err(ProjectError::PrefabDependent(_))
    ));
    parent.entities[0].name = "New base".into();
    child.entities[0].name = "New child".into();
    parent.write(assets.join("base.prefab.ron")).unwrap();
    child.write(assets.join("nested.prefab.ron")).unwrap();
    assert_eq!(
        project
            .reload_prefabs(session.document().scene(), &[])
            .unwrap(),
        BTreeMap::from([(base, parent), (nested, child), (variant, derived)])
    );
}

#[test]
fn prefab_publish_checks_overrides_in_the_already_saved_scene() {
    let directory = project();
    let assets = directory.path().join("assets");
    let path = assets.join("piece.prefab.ron");
    let type_id = ComponentTypeId::new("test.Tiles");
    let field = ComponentFieldSchema::required(
        ComponentFieldId::new("cells"),
        "Cells",
        ComponentFieldPath::from_fields(["cells"]),
        ComponentValueKind::PackedU16,
    );
    let schemas = builtin_component_schemas()
        .unwrap()
        .into_iter()
        .chain([
            ComponentSchema::new(type_id.clone(), "Tiles", ComponentSchemaVersion::ONE)
                .with_fields([field]),
        ]);
    let catalog = ComponentSchemaCatalog::from_components(schemas).unwrap();
    let tiles = |cells| {
        SceneComponent::known(
            ComponentSchemaVersion::ONE,
            ComponentValue::map([("cells", ComponentValue::PackedU16(cells))]),
        )
    };

    let mut source = document(1);
    source.entities[0]
        .components
        .insert(type_id.clone(), tiles(vec![7, 8]));
    source.write_with(&path, catalog.components()).unwrap();
    let original = fs::read(&path).unwrap();
    let id = "01951a29-2e18-7000-9000-000000000001".parse().unwrap();
    sidecar(&path, id, "nara.prefab");
    let mut dependent = document(2);
    dependent.assets.insert(
        "piece".into(),
        SceneAssetRecord {
            id,
            hint: VfsPath::new("piece.prefab.ron").unwrap(),
        },
    );
    let mut instance = PrefabInstance::new(id);
    instance
        .overrides
        .insert("test.Tiles.cells[1]".into(), RawRon::from_ron("9").unwrap());
    dependent.entities[0].prefab = Some(instance);
    dependent.write(assets.join("saved.scene.ron")).unwrap();
    let project = EditorProject::open(directory.path()).unwrap();

    let mut shortened = source.clone();
    shortened.entities[0]
        .components
        .insert(type_id, tiles(vec![7]));
    let expected = BTreeMap::from([(id, source)]);
    let error = project
        .write_prefab(id, &shortened, &expected, &catalog)
        .unwrap_err();
    assert!(matches!(error, ProjectError::PrefabDependent(_)));
    assert!(error.to_string().contains("saved.scene.ron"));
    assert!(matches!(
        error
            .source()
            .and_then(|source| source.downcast_ref::<PrefabError>()),
        Some(PrefabError::Override { .. }),
    ));
    assert_eq!(fs::read(path).unwrap(), original);
}

#[test]
fn prefab_reload_exposes_the_authored_document_error() {
    let directory = project();
    let path = directory.path().join("assets/piece.prefab.ron");
    document(1).write(&path).unwrap();
    let id = "01951a29-2e18-7000-9000-000000000001".parse().unwrap();
    sidecar(&path, id, "nara.prefab");
    let project = EditorProject::open(directory.path()).unwrap();
    fs::write(&path, "Prefab(").unwrap();
    let mut scene = document(2);
    scene.entities[0].prefab = Some(PrefabInstance::new(id));

    let error = project.reload_prefabs(&scene, &[]).unwrap_err();
    assert!(matches!(error, ProjectError::AuthoredDocument(_)));
    assert!(error.to_string().contains("piece.prefab.ron"));
    assert!(matches!(
        error
            .source()
            .and_then(|source| source.downcast_ref::<SceneDocumentError>()),
        Some(SceneDocumentError::Parse(_)),
    ));
}
