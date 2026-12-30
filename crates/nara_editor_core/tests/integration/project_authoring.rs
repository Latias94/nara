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

mod persistence;
