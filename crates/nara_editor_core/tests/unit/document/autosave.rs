use super::*;
use std::fs;

const SCENE: &str = "assets/level.scene.ron";

fn setup() -> tempfile::TempDir {
    let project = tempfile::tempdir().unwrap();
    fs::create_dir(project.path().join("assets")).unwrap();
    let scene = SceneDocument::new("ed031eb8-e6c7-431b-bed0-a9837a7566fb".parse().unwrap());
    scene.write(project.path().join(SCENE)).unwrap();
    project
}

fn open(root: &Path) -> EditorSession {
    let document = EditorDocument::open(root.join(SCENE)).unwrap();
    let mut session = EditorSession::new(document, EditorRegistry::default());
    session.enable_autosave(root).unwrap();
    session
}

fn add(session: &mut EditorSession) {
    let entity = SceneEntity::new(EntityUuid::try_random().unwrap(), "New");
    session.apply(EditorCommand::Create(entity)).unwrap();
}

#[test]
fn default_registry_round_trips_collider_drafts_through_save_and_autosave() {
    use nara_reflect::{ComponentSchemaVersion, ComponentTypeId, ComponentValue};
    let project = setup();
    let path = project.path().join(SCENE);
    let mut scene = SceneDocument::read(&path).unwrap();
    let id = EntityUuid::try_random().unwrap();
    let mut row = SceneEntity::new(id, "Body");
    let collider = ComponentTypeId::new("nara.Collider3dSource");
    row.components.insert(
        collider.clone(),
        SceneComponent::known(
            ComponentSchemaVersion::ONE,
            ComponentValue::map([("shape", ComponentValue::from("mesh_bounds"))]),
        ),
    );
    scene.entities.push(row);
    fs::write(&path, scene.to_ron_authoring_draft_with(&[]).unwrap()).unwrap();
    let mut session = open(project.path());
    assert!(session.registry().editable(&collider).is_err());
    session
        .apply(EditorCommand::Rename {
            entity: id,
            name: "Renamed".into(),
        })
        .unwrap();
    assert!(session.write_autosave().unwrap());
    let mut reopened = open(project.path());
    assert!(reopened.restore_autosave_recovery().unwrap());
    assert_eq!(reopened.document().scene(), session.document().scene());
    reopened.save().unwrap();
    assert_eq!(
        open(project.path()).document().scene(),
        session.document().scene()
    );
    assert!(SceneDocument::read(path).is_err());
}

#[test]
fn autosave_rejects_a_scene_outside_the_project_without_losing_its_binding() {
    let project = setup();
    let other = tempfile::tempdir().unwrap();
    let mut session = open(project.path());
    assert!(matches!(session.enable_autosave(other.path()),
        Err(EditorError::Autosave(error)) if error.kind() == io::ErrorKind::InvalidData
            && error.to_string() == "scene outside project"));
    add(&mut session);
    assert!(session.write_autosave().unwrap());
    assert!(detect_autosave_recovery(project.path(), SCENE).is_some());
}

#[cfg(unix)]
#[test]
fn autosave_binds_to_the_project_even_if_its_symlink_is_removed() {
    let project = setup();
    let aliases = tempfile::tempdir().unwrap();
    let alias = aliases.path().join("project");
    std::os::unix::fs::symlink(project.path(), &alias).unwrap();
    let mut via_alias = open(&alias);
    via_alias.enable_autosave(project.path()).unwrap();
    drop(via_alias);
    let mut session = open(project.path());
    session.enable_autosave(&alias).unwrap();
    add(&mut session);
    assert!(session.write_autosave().unwrap());
    assert_eq!(
        detect_autosave_recovery(&alias, SCENE).unwrap().scene_path,
        SCENE
    );
    fs::remove_file(alias).unwrap();
    add(&mut session);
    assert!(session.write_autosave().unwrap());
    assert_eq!(
        detect_autosave_recovery(project.path(), SCENE)
            .unwrap()
            .scene_path,
        SCENE
    );
}

#[test]
fn recovery_accepts_one_cr_before_lf_and_hashes_the_exact_body() {
    let project = setup();
    let relative = VfsPath::new(SCENE).unwrap();
    let mut session = open(project.path());
    add(&mut session);
    assert!(session.write_autosave().unwrap());
    let path = ProjectWorkspaceLayout::new(project.path())
        .autosave_dir()
        .join(filename(&relative));
    let original = fs::read_to_string(&path).unwrap();
    let (line, body) = original.split_once('\n').unwrap();
    fs::write(&path, format!("{line}\r\n{body}")).unwrap();
    assert_eq!(read(project.path(), &relative).unwrap().1, body);
    let mut reopened = open(project.path());
    assert!(reopened.restore_autosave_recovery().unwrap());
    assert_eq!(reopened.document().scene(), session.document().scene());
    for malformed in [
        line.to_owned(),
        format!("{line}\r\r\n{body}"),
        format!("{line}\r \n{body}"),
        format!("{line}\r\n\r\n{body}"),
        format!("{line}\r\n{body}\r"),
        format!("{HEADER}(bad)\n{body}"),
        format!("{line:<width$}\r\n{body}", width = MAX_HEADER - 1),
    ] {
        fs::write(&path, malformed).unwrap();
        assert_eq!(
            read(project.path(), &relative).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }
}

#[test]
fn recovery_is_atomic_undoable_and_cleared_only_after_commit() {
    let project = setup();
    let root = project.path();
    let original = fs::read(root.join(SCENE)).unwrap();
    let mut session = open(root);
    assert!(!session.write_autosave().unwrap());
    add(&mut session);
    assert!(
        !session
            .autosave_snapshot()
            .unwrap()
            .unwrap()
            .write(&AtomicBool::new(true))
            .unwrap()
    );
    assert!(detect_autosave_recovery(root, SCENE).is_none());
    assert!(session.write_autosave().unwrap());
    add(&mut session);
    assert!(session.write_autosave().unwrap());
    assert_eq!(
        fs::read_dir(ProjectWorkspaceLayout::new(root).autosave_dir())
            .unwrap()
            .count(),
        1
    );
    let metadata = detect_autosave_recovery(root, SCENE).unwrap();
    assert_eq!(metadata.scene_path, SCENE);
    assert_eq!(metadata.base_hash, document_digest(&original));
    let expected = session.document().scene().clone();
    drop(session);

    let mut session = open(root);
    assert!(session.has_autosave_recovery());
    assert!(session.restore_autosave_recovery().unwrap());
    assert!(session.is_dirty());
    assert_eq!(session.document().scene(), &expected);
    assert_eq!(fs::read(root.join(SCENE)).unwrap(), original);
    assert_eq!(fs::read_dir(root.join("assets")).unwrap().count(), 1);
    assert!(session.undo().unwrap());
    assert!(!session.is_dirty());
    assert!(session.redo().unwrap());
    session.save().unwrap();
    assert!(detect_autosave_recovery(root, SCENE).is_none());
    assert_eq!(open(root).document().scene(), &expected);
}

#[test]
fn stale_recovery_blocks_overwrite_and_can_be_discarded() {
    let project = setup();
    let root = project.path();
    let mut session = open(root);
    add(&mut session);
    session.write_autosave().unwrap();
    drop(session);
    let path = root.join(SCENE);
    let mut already_open = open(root);
    let mut bytes = fs::read(&path).unwrap();
    bytes.push(b' ');
    fs::write(&path, &bytes).unwrap();
    assert!(matches!(
        already_open.restore_autosave_recovery(),
        Err(EditorError::ExternalModification(_))
    ));
    let mut reopened = open(root);
    assert!(matches!(
        reopened.restore_autosave_recovery(),
        Err(EditorError::ExternalModification(_))
    ));
    assert!(!reopened.is_dirty());
    reopened.clear_clean_autosave().unwrap();
    add(&mut reopened);
    assert!(!reopened.write_autosave().unwrap());
    assert!(detect_autosave_recovery(root, SCENE).is_some());
    reopened.discard_autosave_recovery().unwrap();
    assert!(detect_autosave_recovery(root, SCENE).is_none());
    assert_eq!(fs::read(path).unwrap(), bytes);
}

#[test]
fn corrupt_snapshot_is_never_applied_or_silently_replaced() {
    let project = setup();
    let root = project.path();
    let mut session = open(root);
    add(&mut session);
    session.write_autosave().unwrap();
    drop(session);
    let file = ProjectWorkspaceLayout::new(root)
        .autosave_dir()
        .join(filename(&VfsPath::new(SCENE).unwrap()));
    let mut bytes = fs::read(&file).unwrap();
    bytes.push(b' ');
    fs::write(&file, &bytes).unwrap();
    let mut reopened = open(root);
    assert!(detect_autosave_recovery(root, SCENE).is_none());
    assert!(reopened.restore_autosave_recovery().is_err());
    assert!(!reopened.is_dirty());
    add(&mut reopened);
    assert!(!reopened.write_autosave().unwrap());
    assert_eq!(fs::read(&file).unwrap(), bytes);
    reopened.discard_autosave_recovery().unwrap();
    assert!(!file.exists());
}

#[test]
fn closing_a_clean_tab_removes_its_own_snapshot() {
    let project = setup();
    let root = project.path();
    let mut session = open(root);
    add(&mut session);
    session.write_autosave().unwrap();
    session.undo().unwrap();
    let mut workspace = DocumentWorkspace::new();
    let id = workspace.open_scene(session).unwrap();
    workspace.close_document(id).unwrap();
    assert!(detect_autosave_recovery(root, SCENE).is_none());
}

#[test]
fn poisoned_autosave_publication_recovers_on_clear_and_snapshot() {
    let project = setup();
    let root = project.path();
    let mut session = open(root);
    add(&mut session);
    assert!(session.write_autosave().unwrap());
    let publication = session.autosave.as_ref().unwrap().publication.clone();
    let _ = std::thread::spawn(move || {
        let _guard = publication.epoch.lock().unwrap();
        panic!("poison autosave epoch mutex");
    })
    .join();
    assert!(
        session
            .autosave
            .as_ref()
            .unwrap()
            .publication
            .epoch
            .is_poisoned()
    );
    // Shutdown / clear_autosave and subsequent snapshot calls must recover without panicking.
    assert!(session.autosave_snapshot().unwrap().is_some());
    session.clear_autosave().unwrap();
    assert!(detect_autosave_recovery(root, SCENE).is_none());
}

#[test]
fn uncertain_publication_protects_recovery_even_from_queued_cleanup_and_close() {
    let project = setup();
    let root = project.path();
    let mut session = open(root);
    add(&mut session);
    assert!(session.write_autosave().unwrap());
    session.undo().unwrap();
    let cleanup = session.autosave_cleanup().unwrap();
    session.redo().unwrap();
    disk::FAIL_SCENE_SYNC.set(true);
    session.save().unwrap();
    cleanup().unwrap();
    assert!(!session.is_dirty());
    assert!(session.autosave_cleanup().is_none());
    session.clear_clean_autosave().unwrap();
    session.clear_autosave().unwrap();
    let mut workspace = DocumentWorkspace::new();
    let id = workspace.open_scene(session).unwrap();
    workspace.close_document(id).unwrap();
    assert!(detect_autosave_recovery(root, SCENE).is_some());
}

#[test]
fn uncertain_save_as_retains_original_until_confirmed_and_rebinds_new_writes() {
    let project = setup();
    let root = project.path();
    let mut session = open(root);
    add(&mut session);
    assert!(session.write_autosave().unwrap());
    let copy = "assets/copy.scene.ron";
    disk::FAIL_SCENE_SYNC.set(true);
    session.save_as(root.join(copy)).unwrap();
    assert!(detect_autosave_recovery(root, SCENE).is_some());
    assert_eq!(session.autosave.as_ref().unwrap().relative.as_str(), copy);
    add(&mut session);
    assert!(session.write_autosave().unwrap());
    assert!(detect_autosave_recovery(root, copy).is_some());
    assert!(detect_autosave_recovery(root, SCENE).is_some());
    session.save().unwrap();
    assert!(detect_autosave_recovery(root, SCENE).is_none());
    add(&mut session);
    assert!(session.write_autosave().unwrap());
    assert!(detect_autosave_recovery(root, copy).is_some());
    assert!(detect_autosave_recovery(root, SCENE).is_none());
}

#[test]
fn confirming_a_copy_never_clears_a_reopened_originals_new_snapshot() {
    let project = setup();
    let root = project.path();
    let mut copy = open(root);
    add(&mut copy);
    assert!(copy.write_autosave().unwrap());
    disk::FAIL_SCENE_SYNC.set(true);
    copy.save_as(root.join("assets/copy.scene.ron")).unwrap();
    let mut original = open(root);
    original.discard_autosave_recovery().unwrap();
    add(&mut original);
    assert!(original.write_autosave().unwrap());
    copy.save().unwrap();
    let mut reopened = open(root);
    assert!(reopened.restore_autosave_recovery().unwrap());
    assert_eq!(reopened.document().scene(), original.document().scene());
}
