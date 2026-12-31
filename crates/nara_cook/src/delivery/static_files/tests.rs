use super::*;
use crate::diagnostics::Diagnostic;

fn stage(project: &Path, staging: &Path, entry: &str) -> Result<(), DeliveryError> {
    stage_extra_files(
        project,
        staging,
        &[entry.into()],
        OsStr::new("Runner.exe"),
        &mut || false,
    )
}

#[test]
fn desktop_static_files_reserve_archive_manifests_and_executable_at_the_bundle_root() {
    let root = tempfile::tempdir().unwrap();
    let staging = root.path().join("staging");
    fs::create_dir(&staging).unwrap();
    for entry in [
        "Game.NPAK",
        "RUNNER.EXE",
        "runner.exe/child.bin",
        "GAME.NPAK/runtime.bin",
        "PSO_MANIFEST.JSON",
        "PSO_MANIFEST.NPSO/runtime.bin",
    ] {
        let error = stage(root.path(), &staging, entry).unwrap_err();
        assert!(
            matches!(&error, DeliveryError::ExtraFile { source, .. } if source.kind() == io::ErrorKind::InvalidInput)
        );
        assert!(error.to_string().contains("reserved"), "{error}");
    }
    assert!(fs::read_dir(staging).unwrap().next().is_none());
}

#[test]
fn desktop_static_files_reject_case_collisions_in_selected_and_copied_directories() {
    let root = tempfile::tempdir().unwrap();
    let nested = root.path().join("runtime/data");
    fs::create_dir_all(&nested).unwrap();
    let first = "\u{130}mage.bin";
    let second = "i\u{307}mage.bin";
    fs::write(nested.join(first), b"file").unwrap();
    match fs::create_dir(nested.join(second)) {
        Ok(()) => (),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => return,
        Err(error) => panic!("could not set up the case collision: {error}"),
    }
    for entry in [format!("runtime/data/{first}"), "runtime".into()] {
        let staging = crate::process::private_tempdir_in(root.path(), ".nara-export-").unwrap();
        let error = stage(root.path(), staging.path(), &entry).unwrap_err();
        let message = error.to_string();
        assert!(
            message.contains("collide when ignoring case")
                && message.contains(first)
                && message.contains(second),
            "{message}"
        );
        assert!(!staging.path().join("runtime/data").exists());
    }
}

#[test]
fn desktop_static_files_reject_staging_inside_the_copied_directory() {
    let root = tempfile::tempdir().unwrap();
    let staging = root.path().join("deploy/runtime/output/staging");
    fs::create_dir_all(&staging).unwrap();
    let error = stage(root.path(), &staging, "deploy/runtime").unwrap_err();
    assert!(
        error
            .to_string()
            .contains("outside every extra_files directory"),
        "{error}"
    );
}

#[test]
fn desktop_static_files_check_recursive_names_and_copy_only_selected_siblings() {
    let root = tempfile::tempdir().unwrap();
    let project = root.path();
    let runtime = project.join("runtime");
    fs::create_dir(&runtime).unwrap();
    for name in ["guest.dll", "config.bin", "My Tool.dll"] {
        fs::write(runtime.join(name), name).unwrap();
    }

    let whitelist = ["runtime/guest.dll".into(), "runtime/config.bin".into()];
    let selected = crate::process::private_tempdir_in(project, ".nara-export-").unwrap();
    stage_extra_files(
        project,
        selected.path(),
        &whitelist,
        OsStr::new("Runner.exe"),
        &mut || false,
    )
    .unwrap();
    for path in &whitelist {
        assert_eq!(
            fs::read_to_string(selected.path().join(path)).unwrap(),
            path.rsplit('/').next().unwrap()
        );
    }
    assert!(!selected.path().join("runtime/My Tool.dll").exists());

    let recursive = crate::process::private_tempdir_in(project, ".nara-export-").unwrap();
    let error = stage(project, recursive.path(), "runtime").unwrap_err();
    assert!(matches!(error, DeliveryError::ExtraFile { path, source }
        if path.ends_with("My Tool.dll") && source.kind() == io::ErrorKind::InvalidInput));
    assert!(!recursive.path().join("runtime/My Tool.dll").exists());
}

#[cfg(unix)]
#[test]
fn desktop_static_files_preserve_execute_bits_and_create_private_directories() {
    let root = tempfile::tempdir().unwrap();
    let project = root.path();
    fs::create_dir_all(project.join("runtime/bin")).unwrap();
    fs::create_dir(project.join("tools")).unwrap();
    for (path, mode) in [
        ("runtime/bin/helper", 0o751),
        ("tools/apphost", 0o710),
        ("tools/config", 0o600),
    ] {
        let input = project.join(path);
        fs::write(&input, path).unwrap();
        fs::set_permissions(input, fs::Permissions::from_mode(mode)).unwrap();
    }

    let staging = crate::process::private_tempdir_in(project, ".nara-export-").unwrap();
    stage_extra_files(
        project,
        staging.path(),
        &[
            "runtime".into(),
            "tools/apphost".into(),
            "tools/config".into(),
        ],
        OsStr::new("runner"),
        &mut || false,
    )
    .unwrap();
    let mode = |path: &str| {
        staging
            .path()
            .join(path)
            .metadata()
            .unwrap()
            .permissions()
            .mode()
            & 0o777
    };
    let regular = mode("tools/config");
    assert_eq!(regular & 0o111, 0);
    assert_eq!(mode("runtime/bin/helper"), regular | 0o111);
    assert_eq!(mode("tools/apphost"), regular | 0o110);
    for directory in ["", "runtime", "runtime/bin", "tools"] {
        assert_eq!(mode(directory), 0o700, "{directory}");
    }
}

#[test]
fn desktop_static_files_stop_during_a_file_copy() {
    let root = tempfile::tempdir().unwrap();
    let staging = root.path().join("staging");
    fs::create_dir(&staging).unwrap();
    let size = 256 * 1024;
    fs::File::create(root.path().join("large.bin"))
        .unwrap()
        .set_len(size)
        .unwrap();
    let partial = staging.join("large.bin");
    let error = stage_extra_files(
        root.path(),
        &staging,
        &["large.bin".into()],
        OsStr::new("Runner.exe"),
        &mut || partial.metadata().is_ok_and(|metadata| metadata.len() > 0),
    )
    .unwrap_err();
    assert!(error.is_interrupted());
    let diagnostic = Diagnostic::from(&error);
    assert_eq!(diagnostic.code, "nara.delivery.interrupted");
    assert_eq!(diagnostic.stage, "export");
    let copied = partial.metadata().unwrap().len();
    assert!(copied > 0 && copied < size);
}

#[test]
fn desktop_static_files_reject_file_and_directory_symlinks() {
    #[cfg(unix)]
    use std::os::unix::fs::{symlink as symlink_dir, symlink as symlink_file};
    #[cfg(windows)]
    use std::os::windows::fs::{symlink_dir, symlink_file};

    let root = tempfile::tempdir().unwrap();
    let project = root.path();
    fs::create_dir(project.join("runtime")).unwrap();
    fs::write(project.join("payload.bin"), b"data").unwrap();
    match symlink_dir(project.join("runtime"), project.join("linked")) {
        Ok(()) => (),
        #[cfg(windows)]
        Err(error)
            if error.raw_os_error()
                == Some(windows_sys::Win32::Foundation::ERROR_PRIVILEGE_NOT_HELD as i32) =>
        {
            return;
        }
        Err(error) => panic!("could not create the test directory link: {error}"),
    }
    symlink_file(
        project.join("payload.bin"),
        project.join("runtime/link.bin"),
    )
    .unwrap();
    for (entry, link) in [
        ("linked/link.bin", "linked"),
        ("runtime/link.bin", "link.bin"),
        ("runtime", "link.bin"),
    ] {
        let staging = tempfile::tempdir_in(project).unwrap();
        let error = stage(project, staging.path(), entry).unwrap_err();
        assert!(
            matches!(&error, DeliveryError::ExtraFile { path, source } if path.ends_with(link) && source.to_string().contains("link")),
            "{error}"
        );
        assert!(!staging.path().join("runtime/link.bin").exists());
    }
}

#[cfg(windows)]
#[test]
fn desktop_static_files_reject_a_junction() {
    let root = tempfile::tempdir().unwrap();
    let project = root.path();
    fs::create_dir_all(project.join("deploy")).unwrap();
    fs::create_dir(project.join("runtime")).unwrap();
    fs::write(project.join("runtime/data.bin"), b"data").unwrap();
    let output = std::process::Command::new("cmd.exe")
        .current_dir(project)
        .args(["/D", "/C", "mklink", "/J", r"deploy\link", "runtime"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    for entry in ["deploy/link/data.bin", "deploy/link", "deploy"] {
        let staging = tempfile::tempdir_in(project).unwrap();
        let error = stage(project, staging.path(), entry).unwrap_err();
        assert!(
            matches!(&error, DeliveryError::ExtraFile { path, source } if path.ends_with("link") && source.to_string().contains("link")),
            "{error}"
        );
        assert!(!staging.path().join("deploy/link").exists());
    }
}

#[test]
fn first_invalid_static_name_is_independent_of_creation_order() {
    for names in [["z z", "a a"], ["a a", "z z"]] {
        let project = tempfile::tempdir().unwrap();
        let staging = tempfile::tempdir().unwrap();
        let source = project.path().join("runtime");
        fs::create_dir(&source).unwrap();
        for name in names {
            fs::write(source.join(name), b"data").unwrap();
        }
        let error = stage(project.path(), staging.path(), "runtime").unwrap_err();
        assert!(
            matches!(error, DeliveryError::ExtraFile { path, .. } if path == source.join("a a"))
        );
    }
}
