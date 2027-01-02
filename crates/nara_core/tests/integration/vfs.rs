use std::io::ErrorKind;

use nara_core::vfs::{AssetSource, MemoryAssetSource, VfsPath};

const FILES: &[(&str, &[u8])] = &[
    ("assets/sub/file.txt", b"nested"),
    ("assets/sub/second.txt", b"second"),
    ("assets/sub-item.txt", b"sibling"),
    ("assets/美術.txt", b"utf8"),
    ("plain.txt", b"root"),
];

fn path(value: &str) -> VfsPath {
    VfsPath::new(value).unwrap()
}

fn assert_source_contract(source: &dyn AssetSource) {
    for (name, bytes) in FILES {
        let name = path(name);
        assert!(source.exists(&name));
        assert_eq!(source.read_bytes(&name).unwrap(), *bytes);
    }
    assert!(source.exists(&VfsPath::ROOT));
    assert_eq!(
        source.list_dir(&VfsPath::ROOT).unwrap(),
        [path("assets"), path("plain.txt")]
    );
    assert!(source.exists(&path("assets")));
    assert_eq!(
        source.list_dir(&path("assets")).unwrap(),
        [
            path("assets/sub"),
            path("assets/sub-item.txt"),
            path("assets/美術.txt")
        ],
    );
    assert_eq!(
        source.read_bytes(&VfsPath::ROOT).unwrap_err().kind(),
        ErrorKind::IsADirectory
    );
    assert_eq!(
        source.list_dir(&path("plain.txt")).unwrap_err().kind(),
        ErrorKind::NotADirectory
    );
    let missing = path("asset");
    assert!(!source.exists(&missing));
    assert_eq!(
        source.read_bytes(&missing).unwrap_err().kind(),
        ErrorKind::NotFound
    );
    assert_eq!(
        source.list_dir(&missing).unwrap_err().kind(),
        ErrorKind::NotFound
    );
}

#[test]
fn portable_paths_reject_escape_and_windows_alias_spelling() {
    for invalid in [
        "",
        "/absolute",
        "drive:C",
        "nested\\entry",
        "nested//entry",
        "nested/",
        "./entry",
        "nested/../entry",
        "nested/.. /entry",
        "nested/trailing.",
        "nested/trailing ",
        "nested/a\0b",
        "nested/NUL.txt",
        "nested/COM¹.png",
        "nested/pipe|name",
    ] {
        assert_eq!(
            VfsPath::new(invalid).unwrap_err().kind(),
            ErrorKind::InvalidInput,
            "{invalid}"
        );
    }
    assert_eq!(
        path("Assets/.hidden/美術.txt").as_str(),
        "Assets/.hidden/美術.txt"
    );
}

#[test]
fn memory_files_replace_without_colliding_with_directories() {
    let mut source = MemoryAssetSource::new();
    assert!(source.list_dir(&VfsPath::ROOT).unwrap().is_empty());
    for (name, bytes) in FILES {
        source.insert(&path(name), *bytes).unwrap();
    }
    assert_eq!(
        source.insert(&path("assets/sub"), []).unwrap_err().kind(),
        ErrorKind::IsADirectory
    );
    assert_eq!(
        source
            .insert(&path("plain.txt/child"), [])
            .unwrap_err()
            .kind(),
        ErrorKind::NotADirectory
    );
    assert_source_contract(&source);
    source
        .insert(&path("plain.txt"), b"updated".to_vec())
        .unwrap();
    assert_eq!(source.read_bytes(&path("plain.txt")).unwrap(), b"updated");
}

#[cfg(any(unix, windows))]
mod native {
    use std::{fs, path::Path};

    use nara_core::vfs::{DirAssetSource, write_atomic};

    use super::*;

    #[test]
    fn bounded_reads_reject_oversized_metadata_and_stream_growth() {
        use nara_core::vfs::{open_and_read_bounded, read_stream_bounded};
        let folder = tempfile::tempdir().unwrap();
        let file = folder.path().join("payload");
        fs::write(&file, b"abcd").unwrap();
        assert_eq!(open_and_read_bounded(&file, 4).unwrap(), b"abcd");
        assert_eq!(open_and_read_bounded(&file, usize::MAX).unwrap(), b"abcd");
        assert_eq!(
            open_and_read_bounded(&file, 3).unwrap_err().kind(),
            ErrorKind::FileTooLarge
        );
        let mut stream = &b"abcdef"[..];
        assert_eq!(
            read_stream_bounded(&mut stream, 3).unwrap_err().kind(),
            ErrorKind::FileTooLarge
        );
        assert_eq!(stream, b"ef");
        fs::write(&file, []).unwrap();
        assert!(open_and_read_bounded(&file, 0).unwrap().is_empty());
    }

    #[cfg(windows)]
    #[test]
    fn rejects_windows_device_and_pipe_spellings_before_open() {
        use nara_core::vfs::open_regular;
        for path in [
            r"\\.\pipe\x",
            r"\\server\pIpE\x",
            r"\\?\UNC\host\IPC$\x",
            r"\\?\GLOBALROOT\Device\x",
            "NUL",
            "CON.txt",
            "aux .log",
            "Prn... ",
            "nested/Com1/entry",
            "x/LPT9.dat",
            "x/COM9 .file",
            "lpt1",
        ] {
            assert_eq!(
                open_regular(Path::new(path)).unwrap_err().kind(),
                ErrorKind::InvalidInput,
                "{path}"
            );
        }
    }

    #[cfg(feature = "native-fs")]
    #[test]
    fn prefixed_stage_is_confined_locked_and_removed_on_drop() {
        let folder = tempfile::tempdir().unwrap();
        let mut dir = nara_core::fs::SafeDir::open_root(folder.path()).unwrap();
        assert!(dir.stage_file_with_prefix("../outside", false).is_err());
        {
            let staged = dir.stage_file_with_prefix(".test-", false).unwrap();
            staged.try_lock().unwrap();
            let entry = fs::read_dir(folder.path())
                .unwrap()
                .next()
                .unwrap()
                .unwrap();
            assert!(entry.file_name().to_str().unwrap().starts_with(".test-"));
            let second = fs::File::open(entry.path()).unwrap();
            assert!(matches!(
                second.try_lock_shared(),
                Err(fs::TryLockError::WouldBlock)
            ));
        }
        assert!(dir.read_dir().unwrap().is_empty());
    }

    #[test]
    fn directory_source_has_the_same_read_and_listing_contract() {
        let root = tempfile::tempdir().unwrap();
        for (name, bytes) in FILES {
            let file = root.path().join(name);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(file, bytes).unwrap();
        }
        let source = DirAssetSource::new(root.path()).unwrap();
        assert_source_contract(&source);
    }

    #[cfg(unix)]
    #[test]
    fn development_symlinks_must_resolve_inside_the_source_root() {
        use std::os::unix::fs::symlink;

        let sandbox = tempfile::tempdir().unwrap();
        let root = sandbox.path().join("assets");
        fs::create_dir(&root).unwrap();
        fs::write(root.join("inside.txt"), b"inside").unwrap();
        fs::write(sandbox.path().join("outside.txt"), b"outside").unwrap();
        symlink("inside.txt", root.join("alias.txt")).unwrap();
        symlink("../outside.txt", root.join("escape.txt")).unwrap();

        let source = DirAssetSource::new(&root).unwrap();
        assert_eq!(source.read_bytes(&path("alias.txt")).unwrap(), b"inside");
        assert_eq!(
            source.read_bytes(&path("escape.txt")).unwrap_err().kind(),
            ErrorKind::PermissionDenied
        );
        assert_eq!(
            source.list_dir(&VfsPath::ROOT).unwrap(),
            [path("alias.txt"), path("inside.txt")]
        );
    }

    #[test]
    fn atomic_write_creates_and_replaces_and_cleans_up_after_failure() {
        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("content.tmp");
        write_atomic(&target, b"initial contents").unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"initial contents");
        write_atomic(&target, b"new").unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"new");

        let directory = root.path().join("directory");
        fs::create_dir(&directory).unwrap();
        assert!(write_atomic(&directory, b"invalid replacement").is_err());
        assert!(directory.is_dir());
        let mut invalid = target.as_os_str().to_owned();
        invalid.push("\0suffix");
        assert_eq!(
            write_atomic(Path::new(&invalid), b"invalid filename")
                .unwrap_err()
                .kind(),
            ErrorKind::InvalidInput
        );
        assert_eq!(fs::read(&target).unwrap(), b"new");
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 2);
    }

    #[cfg(windows)]
    #[test]
    fn an_open_windows_target_can_reject_replacement_without_losing_bytes() {
        use std::os::windows::fs::OpenOptionsExt;

        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("content.txt");
        fs::write(&target, b"previous").unwrap();
        let held = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&target)
            .unwrap();
        assert!(write_atomic(&target, b"replacement").is_err());
        drop(held);
        assert_eq!(fs::read(&target).unwrap(), b"previous");
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 1);
    }

    fn create_dir_link(target: &Path, link: &Path) {
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(target, link).unwrap();
        }
        #[cfg(windows)]
        {
            // Prefer an NTFS directory junction so the test runs reliably without Developer Mode
            // or elevated symlink privileges, and exercises Windows reparse point handling.
            let status = std::process::Command::new("cmd")
                .args(["/c", "mklink", "/J"])
                .arg(link)
                .arg(target)
                .output()
                .unwrap();
            assert!(
                status.status.success(),
                "mklink /J failed: stdout={} stderr={}",
                String::from_utf8_lossy(&status.stdout),
                String::from_utf8_lossy(&status.stderr)
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn directory_source_rejects_fifo_reads() {
        let dir = tempfile::tempdir().unwrap();
        let fifo_path = dir.path().join("pipe");
        assert!(
            std::process::Command::new("mkfifo")
                .arg(&fifo_path)
                .status()
                .unwrap()
                .success()
        );
        assert_eq!(
            nara_core::vfs::open_regular(&fifo_path).unwrap_err().kind(),
            ErrorKind::InvalidInput
        );
        let source = DirAssetSource::new(dir.path()).unwrap();
        assert_eq!(
            source.read_bytes(&path("pipe")).unwrap_err().kind(),
            ErrorKind::InvalidInput
        );
    }

    #[cfg(unix)]
    #[test]
    fn open_regular_rejects_symlinks_without_following() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let real_file = dir.path().join("real.txt");
        let real_subdir = dir.path().join("real_dir");
        fs::write(&real_file, b"payload").unwrap();
        fs::create_dir(&real_subdir).unwrap();
        fs::write(real_subdir.join("nested.txt"), b"nested").unwrap();

        let file_link = dir.path().join("file_link.txt");
        let dir_link = dir.path().join("dir_link");
        let dangling_link = dir.path().join("dangling_link.txt");
        symlink(&real_file, &file_link).unwrap();
        symlink(&real_subdir, &dir_link).unwrap();
        symlink(dir.path().join("missing.txt"), &dangling_link).unwrap();

        for link in [&file_link, &dir_link, &dangling_link] {
            assert_eq!(
                nara_core::vfs::open_regular(link).unwrap_err().kind(),
                ErrorKind::InvalidInput,
                "expected InvalidInput for symlink {}",
                link.display()
            );
            assert_eq!(
                nara_core::vfs::open_and_read_bounded(link, 64)
                    .unwrap_err()
                    .kind(),
                ErrorKind::InvalidInput,
                "expected InvalidInput for open_and_read_bounded on {}",
                link.display()
            );
        }

        // Regular files still open cleanly (including through a symlinked ancestor directory,
        // matching POSIX O_NOFOLLOW semantics on the final component).
        assert_eq!(
            nara_core::vfs::open_and_read_bounded(&real_file, 64).unwrap(),
            b"payload"
        );
        assert_eq!(
            nara_core::vfs::open_and_read_bounded(&dir_link.join("nested.txt"), 64).unwrap(),
            b"nested"
        );
    }

    #[test]
    fn link_checks_inspect_links_before_parent_steps() {
        use nara_core::vfs::{reject_link_components, reject_link_components_under};
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir(root.join("real")).unwrap();
        create_dir_link(&root.join("real"), &root.join("link"));
        for (name, valid) in [("real", true), ("link", false)] {
            // Preserve the raw traversal even when the temporary root has a verbatim prefix.
            let mut raw = root.join(name).into_os_string();
            let sep = std::path::MAIN_SEPARATOR;
            raw.push(format!("{sep}..{sep}file"));
            let target = std::path::PathBuf::from(raw);
            for result in [
                reject_link_components(&target),
                reject_link_components_under(root, &target),
            ] {
                if valid {
                    result.unwrap();
                } else {
                    assert_eq!(result.unwrap_err().kind(), ErrorKind::InvalidInput);
                }
            }
        }
        #[cfg(feature = "native-fs")]
        {
            let entries = nara_core::fs::SafeDir::open_root(root)
                .unwrap()
                .read_dir()
                .unwrap();
            assert!(
                entries
                    .iter()
                    .any(|entry| entry.name == "real" && entry.is_dir)
            );
            assert!(
                entries
                    .iter()
                    .any(|entry| entry.name == "link" && !entry.is_dir)
            );
        }
    }

    #[test]
    fn canonical_path_resolves_dangling_intermediate_links_and_detects_escape() {
        use nara_core::vfs::{canonical_path, contains_path};

        let sandbox = tempfile::tempdir().unwrap();
        let root = sandbox.path().join("root");
        let outside = sandbox.path().join("outside");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&outside).unwrap();

        // Dangling intermediate link pointing outside the root to a missing target directory.
        let missing_outside = outside.join("missing_target");
        create_dir_link(&missing_outside, &root.join("escape_dangling"));

        let canonical_root = canonical_path(&root).unwrap();
        let canonical_outside = canonical_path(&outside).unwrap();
        let resolved = canonical_path(&root.join("escape_dangling/nested/file.txt")).unwrap();
        assert!(!contains_path(&canonical_root, &resolved));
        assert!(contains_path(&canonical_outside, &resolved));
        assert!(resolved.ends_with(Path::new("missing_target").join("nested").join("file.txt")));

        // A missing component followed by `..` must still resolve a sibling escaping link.
        create_dir_link(&outside, &root.join("escape_live"));
        let sneaky = canonical_path(&root.join("nonexistent/../escape_live/child.bin")).unwrap();
        assert!(!contains_path(&canonical_root, &sneaky));
        assert!(contains_path(&canonical_outside, &sneaky));
    }

    #[test]
    fn canonical_path_rejects_traversing_through_regular_file_while_preserving_missing_parent_collapse()
     {
        use nara_core::vfs::canonical_path;

        let sandbox = tempfile::tempdir().unwrap();
        let dir = sandbox.path();
        let file = dir.join("regular.txt");
        let existing = dir.join("existing.txt");
        fs::write(&file, b"file").unwrap();
        fs::write(&existing, b"existing").unwrap();

        let canonical_file = canonical_path(&file).unwrap();
        let canonical_existing = canonical_path(&existing).unwrap();
        assert_eq!(canonical_file, fs::canonicalize(&file).unwrap());
        assert_eq!(canonical_existing, fs::canonicalize(&existing).unwrap());

        // Traversing `..` or any child component through an existing regular file must fail
        // with NotADirectory on both Unix and Windows.
        for bad in [
            file.join("..").join("existing.txt"),
            file.join(".."),
            file.join("child"),
            file.join("..").join("missing.txt"),
        ] {
            assert_eq!(
                canonical_path(&bad).unwrap_err().kind(),
                ErrorKind::NotADirectory,
                "{}",
                bad.display()
            );
        }

        // Traversing `..` through a symlink targeting a regular file must also fail with
        // NotADirectory.
        #[cfg(unix)]
        {
            let link = dir.join("link_to_regular.txt");
            std::os::unix::fs::symlink(&file, &link).unwrap();
            assert_eq!(
                canonical_path(&link.join("..").join("existing.txt"))
                    .unwrap_err()
                    .kind(),
                ErrorKind::NotADirectory
            );
        }

        // Missing components followed by `..` must still collapse to existing or missing siblings.
        assert_eq!(
            canonical_path(&dir.join("missing/../existing.txt")).unwrap(),
            canonical_existing
        );
        let missing_sibling = canonical_path(&dir.join("missing/nested/../other.txt")).unwrap();
        assert_eq!(
            missing_sibling,
            fs::canonicalize(dir)
                .unwrap()
                .join("missing")
                .join("other.txt")
        );
    }

    #[test]
    fn canonical_path_rejects_link_loops_and_chains_over_40_hops() {
        use nara_core::vfs::canonical_path;

        let sandbox = tempfile::tempdir().unwrap();
        let dir = sandbox.path();

        // Two-node cycle (`loop_a -> loop_b`, `loop_b -> loop_a`).
        let a = dir.join("loop_a");
        let b = dir.join("loop_b");
        create_dir_link(&b, &a);
        create_dir_link(&a, &b);
        assert_eq!(
            canonical_path(&a).unwrap_err().kind(),
            ErrorKind::InvalidInput
        );
        assert_eq!(
            canonical_path(&a.join("missing.txt")).unwrap_err().kind(),
            ErrorKind::InvalidInput
        );

        // Acyclic 41-hop chain (`hop_0 -> hop_1 -> ... -> hop_41 -> real_leaf`).
        let leaf = dir.join("real_leaf");
        fs::create_dir(&leaf).unwrap();
        let mut target = leaf;
        for index in (0..41).rev() {
            let link = dir.join(format!("hop_{index:02}"));
            create_dir_link(&target, &link);
            target = link;
        }
        assert_eq!(
            canonical_path(&target).unwrap_err().kind(),
            ErrorKind::InvalidInput
        );
        assert_eq!(
            canonical_path(&target.join("future.txt"))
                .unwrap_err()
                .kind(),
            ErrorKind::InvalidInput
        );
    }

    #[test]
    fn reject_link_components_under_allows_trusted_ancestors_and_rejects_interior_links() {
        use nara_core::vfs::{canonical_path, reject_link_components_under};

        let sandbox = tempfile::tempdir().unwrap();
        let real_mount = sandbox.path().join("real_mount");
        let proj = real_mount.join("project");
        let real_sub = proj.join("real_sub");
        fs::create_dir_all(&real_sub).unwrap();

        // Trusted ancestor above `base` is a link (simulating macOS `/var/folders` or mounted repo).
        let linked_mount = sandbox.path().join("linked_mount");
        create_dir_link(&real_mount, &linked_mount);
        let linked_proj = linked_mount.join("project");

        // Clean path under `linked_proj` must pass even though `linked_mount` is a link.
        reject_link_components_under(&linked_proj, &linked_proj.join("out/new_file.txt")).unwrap();

        // Verbatim canonical base + ordinary target spelling (including 8.3/alias spellings)
        // must work cleanly while still rejecting interior links beneath the aliased base.
        let canonical_proj = canonical_path(&proj).unwrap();
        reject_link_components_under(&canonical_proj, &proj.join("out/new_file.txt")).unwrap();
        reject_link_components_under(&canonical_proj, &linked_proj.join("out/new_file.txt"))
            .unwrap();

        // Interior live link, dangling link, and self-loop link beneath `base` must be rejected.
        create_dir_link(&real_sub, &proj.join("interior_link"));
        create_dir_link(&proj.join("missing_dir"), &proj.join("dangling_link"));
        create_dir_link(&proj, &proj.join("loop_to_base"));
        assert_eq!(
            reject_link_components_under(&linked_proj, &linked_proj.join("interior_link/out"))
                .unwrap_err()
                .kind(),
            ErrorKind::InvalidInput
        );
        assert_eq!(
            reject_link_components_under(&canonical_proj, &linked_proj.join("interior_link/out"))
                .unwrap_err()
                .kind(),
            ErrorKind::InvalidInput
        );
        assert_eq!(
            reject_link_components_under(&canonical_proj, &linked_proj.join("loop_to_base/out"))
                .unwrap_err()
                .kind(),
            ErrorKind::InvalidInput
        );
        assert_eq!(
            reject_link_components_under(&canonical_proj, &proj.join("dangling_link/out"))
                .unwrap_err()
                .kind(),
            ErrorKind::InvalidInput
        );

        // Paths escaping or outside `base` must be rejected.
        assert_eq!(
            reject_link_components_under(&linked_proj, &linked_proj.join("../escape/out"))
                .unwrap_err()
                .kind(),
            ErrorKind::InvalidInput
        );
        assert_eq!(
            reject_link_components_under(&proj, &sandbox.path().join("other/out"))
                .unwrap_err()
                .kind(),
            ErrorKind::InvalidInput
        );
    }

    #[cfg(feature = "native-fs")]
    #[test]
    fn safe_dir_open_canonical_root_and_write_atomic_confine_writes() {
        use nara_core::fs::SafeDir;

        let sandbox = tempfile::tempdir().unwrap();
        let real_dir = sandbox.path().join("real_dir");
        fs::create_dir(&real_dir).unwrap();
        let linked_dir = sandbox.path().join("linked_dir");
        create_dir_link(&real_dir, &linked_dir);

        let dir = SafeDir::open_canonical_root(&linked_dir).unwrap();
        dir.write_atomic("state.json", b"v1", false).unwrap();
        assert_eq!(fs::read(real_dir.join("state.json")).unwrap(), b"v1");

        dir.write_atomic("state.json", b"v2-updated", false)
            .unwrap();
        assert_eq!(
            fs::read(real_dir.join("state.json")).unwrap(),
            b"v2-updated"
        );
        assert_eq!(fs::read_dir(&real_dir).unwrap().count(), 1);

        assert_eq!(
            dir.write_atomic("../escape.txt", b"no", false)
                .unwrap_err()
                .kind(),
            ErrorKind::InvalidInput
        );
        assert_eq!(
            dir.write_atomic("nested/file.txt", b"no", false)
                .unwrap_err()
                .kind(),
            ErrorKind::InvalidInput
        );

        // Replacing a symlink name must not overwrite the external file it pointed to.
        let outside = sandbox.path().join("outside.txt");
        fs::write(&outside, b"untouched").unwrap();
        let link_file = real_dir.join("linked.txt");
        let linked = {
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink(&outside, &link_file).is_ok()
            }
            #[cfg(windows)]
            {
                std::os::windows::fs::symlink_file(&outside, &link_file).is_ok()
            }
        };
        if linked {
            dir.write_atomic("linked.txt", b"replaced", false).unwrap();
            assert_eq!(fs::read(&outside).unwrap(), b"untouched");
            assert_eq!(fs::read(&link_file).unwrap(), b"replaced");
            assert!(!nara_core::fs::is_link_at(&link_file).unwrap());
        }
    }

    #[cfg(feature = "native-fs")]
    #[test]
    fn safe_dir_open_root_rejects_trailing_separator_links_and_preserves_roots() {
        use nara_core::fs::{LinkedEntry, SafeDir, is_link_at};

        let sandbox = tempfile::tempdir().unwrap();
        let real_dir = sandbox.path().join("real_dir");
        fs::create_dir(&real_dir).unwrap();
        let linked_dir = sandbox.path().join("linked_dir");
        create_dir_link(&real_dir, &linked_dir);

        let with_suffix = |base: &Path, suffix: &str| {
            let mut raw = base.as_os_str().to_owned();
            raw.push(suffix);
            std::path::PathBuf::from(raw)
        };

        let sep = std::path::MAIN_SEPARATOR_STR;
        let single_sep = with_suffix(&linked_dir, sep);
        let double_sep = with_suffix(&linked_dir, &format!("{sep}{sep}"));
        for candidate in [&linked_dir, &single_sep, &double_sep] {
            assert!(
                is_link_at(candidate).unwrap(),
                "expected is_link_at=true for {}",
                candidate.display()
            );
            for result in [
                SafeDir::open_root(candidate),
                SafeDir::open_for_lookup(candidate),
            ] {
                let err = result.unwrap_err();
                assert_eq!(
                    err.kind(),
                    ErrorKind::PermissionDenied,
                    "expected PermissionDenied for {}",
                    candidate.display()
                );
                assert!(
                    err.get_ref().is_some_and(|e| e.is::<LinkedEntry>()),
                    "expected LinkedEntry for {}",
                    candidate.display()
                );
            }
        }

        // Real directories with trailing separators still open cleanly.
        let real_trailing = with_suffix(&real_dir, sep);
        let opened = SafeDir::open_root(&real_trailing).unwrap();
        assert!(
            opened
                .is_same_directory(&SafeDir::open_root(&real_dir).unwrap())
                .unwrap()
        );

        #[cfg(unix)]
        {
            // Filesystem root `/` is preserved.
            SafeDir::open_root(Path::new("/")).unwrap();

            // Symlink to a regular file with a trailing slash is also rejected as a link.
            let real_file = sandbox.path().join("real_file.txt");
            fs::write(&real_file, b"ok").unwrap();
            let linked_file = sandbox.path().join("linked_file.txt");
            std::os::unix::fs::symlink(&real_file, &linked_file).unwrap();
            let err = SafeDir::open_root(&with_suffix(&linked_file, "/")).unwrap_err();
            assert_eq!(err.kind(), ErrorKind::PermissionDenied);
            assert!(err.get_ref().is_some_and(|e| e.is::<LinkedEntry>()));

            // On platforms where `/tmp` is itself a symlink (e.g. macOS -> `/private/tmp`),
            // `/tmp/` must NOT bypass `O_NOFOLLOW`.
            if is_link_at(Path::new("/tmp")).unwrap_or(false) {
                let err = SafeDir::open_root(Path::new("/tmp/")).unwrap_err();
                assert_eq!(err.kind(), ErrorKind::PermissionDenied);
                assert!(err.get_ref().is_some_and(|e| e.is::<LinkedEntry>()));
            }
        }
    }

    #[test]
    fn dir_asset_source_list_dir_filters_escaping_and_dangling_links() {
        let sandbox = tempfile::tempdir().unwrap();
        let root = sandbox.path().join("assets");
        let inside_dir = root.join("inside_dir");
        let outside_dir = sandbox.path().join("outside_dir");
        fs::create_dir_all(&inside_dir).unwrap();
        fs::create_dir_all(&outside_dir).unwrap();
        fs::write(inside_dir.join("ok.txt"), b"ok").unwrap();
        fs::write(outside_dir.join("secret.txt"), b"secret").unwrap();

        create_dir_link(&inside_dir, &root.join("in_root_link"));
        create_dir_link(&outside_dir, &root.join("escape_link"));
        create_dir_link(&outside_dir.join("missing"), &root.join("dangling_link"));

        let source = DirAssetSource::new(&root).unwrap();
        assert!(source.exists(&path("in_root_link")));
        assert!(!source.exists(&path("escape_link")));
        assert!(!source.exists(&path("dangling_link")));
        assert_eq!(
            source.list_dir(&VfsPath::ROOT).unwrap(),
            [path("in_root_link"), path("inside_dir")]
        );
    }
}

#[test]
#[cfg(all(feature = "native-fs", any(unix, windows)))]
fn destination_volume_handles_unicode_missing_suffix_and_files() {
    use nara_core::fs::available_space;
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().join("美術");
    std::fs::create_dir(&dir).unwrap();
    let file = dir.join("slot.bin");
    std::fs::write(&file, []).unwrap();
    for path in [
        &dir,
        &file,
        &dir.join("a/b/c"),
        std::path::Path::new("foo.bin"),
    ] {
        assert!(available_space(path).unwrap().is_some());
    }
    assert!(available_space(&file.join("child")).is_err());
    assert_eq!(
        available_space(&dir.join("a\0b")).unwrap_err().kind(),
        ErrorKind::InvalidInput
    );
}

#[test]
#[cfg(not(all(feature = "native-fs", any(unix, windows))))]
fn portable_volume_probe_is_unknown() {
    assert_eq!(
        nara_core::fs::available_space(std::path::Path::new("slot.bin")).unwrap(),
        None
    );
}
