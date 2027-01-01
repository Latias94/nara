use super::*;

const BUILD_SCRIPT: &str = "cargo:rerun-if-changed=build.rs\n";

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/unit/fixtures")
        .join(name)
        .canonicalize()
        .unwrap()
}

fn output(resolver: &MultiRootResolver) -> String {
    let mut bytes = Vec::new();
    resolver.write_dependencies(&mut bytes).unwrap();
    String::from_utf8(bytes).unwrap()
}

fn line(file: &Path) -> String {
    format!("cargo:rerun-if-changed={}\n", display_path(file))
}

#[test]
fn empty_emissions_register_the_build_script_once() {
    let resolver = MultiRootResolver::default();
    assert_eq!(output(&resolver), BUILD_SCRIPT);
    assert_eq!(output(&resolver), "");
    let fragment = fixture("conditional_imports/main.wesl");
    resolver.read_fragment(&fragment).unwrap();
    assert_eq!(output(&resolver), line(&fragment));
}

#[test]
fn tracks_only_resolved_files_across_conditional_and_transitive_imports() {
    let root = fixture("conditional_imports");
    let shared = root.join("shared");
    let resolver = MultiRootResolver::default()
        .mount_namespaces(&root, &["main"])
        .mount_namespaces(&shared, &["middle", "leaf", "unused"]);
    let module = "package::main".parse().unwrap();
    let mut options = compiler_options();
    options.features.set("ENABLED", false);
    wesl::compile(&module, &options, &resolver).unwrap();
    assert_eq!(
        output(&resolver),
        format!("{BUILD_SCRIPT}{}", line(&root.join("main.wesl")))
    );

    options.features.set("ENABLED", true);
    wesl::compile(&module, &options, &resolver).unwrap();
    assert_eq!(
        output(&resolver),
        format!(
            "{}{}",
            line(&shared.join("leaf.wesl")),
            line(&shared.join("middle.wesl"))
        )
    );
}

#[test]
fn catalogs_emit_sorted_inputs_once_even_when_a_fragment_is_also_imported() {
    let root = fixture("conditional_imports/shared");
    let resolver = MultiRootResolver::new([root.clone()]);
    let middle = root.join("middle.wesl");
    resolver.read_fragment(&middle).unwrap();
    resolver
        .resolve_source(&"package::middle".parse().unwrap())
        .unwrap();
    resolver.fs_path(&"package::leaf".parse().unwrap()).unwrap();
    assert_eq!(
        output(&resolver),
        format!(
            "{BUILD_SCRIPT}{}{}",
            line(&root.join("leaf.wesl")),
            line(&middle)
        )
    );
    assert_eq!(output(&resolver), "");
    resolver.read_fragment(&middle).unwrap();
    resolver
        .fs_path(&"package::unused".parse().unwrap())
        .unwrap();
    assert_eq!(output(&resolver), line(&root.join("unused.wesl")));
}

#[test]
fn overlapping_mounts_watch_only_the_nearest_existing_ancestor_of_a_miss() {
    let local = fixture("conditional_imports");
    let shared = fixture("overlay");
    let module = "package::shared::nested::value".parse().unwrap();
    let file = shared.join("shared").join("nested").join("value.wesl");
    for resolver in [
        MultiRootResolver::new([local.clone(), shared.clone()]),
        MultiRootResolver::default()
            .mount_namespaces(&local, &["shared"])
            .mount_namespaces(&shared, &["shared"]),
    ] {
        assert_eq!(resolver.fs_path(&module).unwrap(), file);
        assert_eq!(
            output(&resolver),
            format!(
                "{BUILD_SCRIPT}{}{}",
                line(&local.join("shared")),
                line(&file)
            )
        );
    }
}

#[test]
fn disjoint_namespaces_skip_both_missing_and_shadowing_candidates() {
    let local = fixture("overlay");
    let shared = fixture("conditional_imports");
    let resolver = MultiRootResolver::default()
        .mount_namespaces(local, &["local"])
        .mount_namespaces(&shared, &["shared"]);
    for name in ["leaf", "middle"] {
        let module = format!("package::shared::{name}").parse().unwrap();
        assert_eq!(
            resolver.fs_path(&module).unwrap(),
            shared.join("shared").join(format!("{name}.wesl"))
        );
    }
    assert_eq!(
        output(&resolver),
        format!(
            "{BUILD_SCRIPT}{}{}",
            line(&shared.join("shared").join("leaf.wesl")),
            line(&shared.join("shared").join("middle.wesl"))
        )
    );
}

struct TempMount(PathBuf);

impl TempMount {
    fn new(prefix: &str) -> Self {
        let id = nara_core::EntityUuid::try_random().unwrap();
        let parent = env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(Path::to_path_buf))
            .unwrap_or_else(env::temp_dir);
        let dir = parent.join(format!("nara-shader-{prefix}-{id}"));
        fs::create_dir(&dir).unwrap();
        Self(dir.canonicalize().unwrap())
    }
}

impl Drop for TempMount {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn wgsl_fallback_watches_for_a_preferred_wesl_sibling() {
    let mount = TempMount::new("wgsl-fallback");
    let wgsl = mount.0.join("leaf.wgsl");
    fs::write(&wgsl, "const X = 1u;").unwrap();
    let resolver = MultiRootResolver::new([mount.0.clone()]);
    let file = resolver.fs_path(&"package::leaf".parse().unwrap()).unwrap();
    assert_eq!(file, wgsl);
    assert_eq!(
        output(&resolver),
        format!("{BUILD_SCRIPT}{}{}", line(&mount.0), line(&file))
    );
}

#[test]
fn missing_packed_shader_identifies_the_requested_name() {
    let packed = PackedBuiltins {
        out: PathBuf::new(),
        sources: vec![("flat", "wgsl".into())],
    };
    assert_eq!(packed.source("flat").unwrap(), "wgsl");
    let error = packed.source("normal").unwrap_err();
    assert_eq!(error.name(), "normal");
    assert_eq!(error.to_string(), "missing packed shader normal");
}

#[cfg(any(unix, windows))]
#[test]
fn linked_files_and_directories_inside_a_mount_are_rejected() {
    #[cfg(unix)]
    use std::os::unix::fs::{symlink as symlink_dir, symlink as symlink_file};
    #[cfg(windows)]
    use std::os::windows::fs::{symlink_dir, symlink_file};

    let mount = TempMount::new("links");
    let root = &mount.0;
    fs::create_dir(root.join("real")).unwrap();
    let file = root.join("real").join("value.wesl");
    fs::write(&file, "const X = 1u;").unwrap();
    let alias = root.join("alias.wesl");
    let link = symlink_file(&file, &alias);
    #[cfg(windows)]
    if link.as_ref().is_err_and(|e| e.raw_os_error() == Some(1314)) {
        // Windows requires Developer Mode or the symbolic link privilege.
        return;
    }
    link.unwrap();
    symlink_dir(root.join("real"), root.join("linked")).unwrap();
    let resolver = MultiRootResolver::new([root.clone()]);
    for (module, path) in [
        ("package::alias", alias),
        (
            "package::linked::value",
            root.join("linked").join("value.wesl"),
        ),
    ] {
        let module = module.parse().unwrap();
        for error in [
            resolver.fs_path(&module).unwrap_err(),
            resolver.resolve_source(&module).unwrap_err(),
        ] {
            assert!(
                matches!(error, ResolveError::ModuleNotFound(_, reason) if reason.contains("symlinked shader inputs"))
            );
        }
        assert_eq!(
            resolver.read_fragment(&path).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
    }
    assert_eq!(output(&resolver), BUILD_SCRIPT);
}
