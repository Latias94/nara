use std::{
    collections::{BTreeMap, BTreeSet, btree_map::Entry},
    env,
    ffi::{OsStr, OsString},
    fs, io,
    path::{Path, PathBuf},
    process::ExitStatus,
};

use nara_asset::source::SourceDirectory;

use crate::{
    ProjectDelivery,
    manifest::is_web_static_path,
    play::{
        BuildEvent, BuildRequest, ProjectTrust, build_interruptible, capture_stdout,
        cargo_executable, program_path, run_tool,
    },
};

use super::{DeliveryError, GAME_ARCHIVE, check_stop};

pub(super) const TARGET: &str = "wasm32-unknown-unknown";
pub(super) const GAME_WASM: &str = "game_bg.wasm";
const GAME_JS: &str = "game.js";
const RESERVED: &[&str] = &[
    "index.html",
    "boot.js",
    "style.css",
    GAME_JS,
    GAME_WASM,
    GAME_ARCHIVE,
    "package.json",
    "snippets",
];

pub(super) fn preflight(
    request: &BuildRequest<'_>,
    stop: &mut impl FnMut() -> bool,
    emit: &mut impl FnMut(BuildEvent),
) -> Result<PathBuf, DeliveryError> {
    check_target(request.project_dir, stop, emit)?;
    let required = dependency_version(request, stop, emit)?;
    find_bindgen(request.project_dir, required, stop, emit)
}

pub(super) fn stage(
    request: &BuildRequest<'_>,
    staging: &Path,
    bindgen: &Path,
    trust: ProjectTrust,
    stop: &mut impl FnMut() -> bool,
    emit: &mut impl FnMut(BuildEvent),
) -> Result<(), DeliveryError> {
    let project = request.project_dir;
    let executable = build_interruptible(request, trust, &mut *stop, &mut *emit)?;
    if executable.extension() != Some(OsStr::new("wasm")) {
        return Err(DeliveryError::InvalidWasmArtifact(executable));
    }
    let arguments = [
        "--target".into(),
        "web".into(),
        "--no-typescript".into(),
        "--out-dir".into(),
        staging.as_os_str().to_owned(),
        "--out-name".into(),
        "game".into(),
        executable.into_os_string(),
    ];
    wait_for_tool("wasm-bindgen", stop, |stop| {
        let status = run_tool(project, bindgen, &arguments, stop, |line| {
            emit(BuildEvent::Output(line));
        })?;
        Ok((status, ()))
    })?;
    check_stop(stop)?;
    for name in [GAME_JS, GAME_WASM] {
        let file = staging.join(name);
        if !file
            .metadata()
            .is_ok_and(|metadata| metadata.is_file() && metadata.len() > 0)
        {
            return Err(DeliveryError::IncompleteWebBundle(file));
        }
    }
    Ok(())
}

pub(super) fn stage_page(
    project: &Path,
    staging: &Path,
    profile: &ProjectDelivery,
    title: &str,
    stop: &mut impl FnMut() -> bool,
) -> Result<(), DeliveryError> {
    let boot_module = profile.web_boot_module.as_deref();
    if let Some(directory) = &profile.web_static_dir {
        stage_static_files(project, staging, directory, boot_module, stop)?;
    } else if boot_module.is_some() {
        return Err(DeliveryError::WebBootRequiresStaticDir);
    }
    fs::write(staging.join("index.html"), game_page(title, boot_module))?;
    fs::write(staging.join("boot.js"), include_str!("web/boot.js"))?;
    fs::write(staging.join("style.css"), include_str!("web/style.css"))?;
    Ok(())
}

fn stage_static_files(
    project: &Path,
    staging: &Path,
    directory: &str,
    boot_module: Option<&str>,
    stop: &mut impl FnMut() -> bool,
) -> Result<(), DeliveryError> {
    let mut source = project.to_owned();
    let mut root =
        SourceDirectory::open_root(project).map_err(|error| static_io(project, error))?;
    for part in directory.split('/') {
        source.push(part);
        root = root
            .open_dir(part)
            .map_err(|error| static_io(&source, error))?;
    }
    if root
        .contains_directory(staging)
        .map_err(|error| static_io(&source, error))?
    {
        return Err(invalid_static_path(
            source,
            "choose an export destination outside web_static_dir",
        ));
    }

    let mut missing_module = boot_module.map(|module| {
        let path = module.strip_prefix("./").unwrap_or(module);
        (module, Path::new(path))
    });
    let children = static_children(&mut root, &source, true, stop)?;
    let mut pending = vec![(root, PathBuf::new(), children.into_iter())];
    while let Some((parent, relative, children)) = pending.last_mut() {
        let Some((name, is_dir)) = children.next() else {
            pending.pop();
            continue;
        };
        check_stop(stop)?;
        let path = relative.join(&name);
        let input = source.join(&path);
        let destination = staging.join(&path);
        if is_dir {
            let mut child = parent
                .open_dir(&name)
                .map_err(|error| static_io(&input, error))?;
            let children = static_children(&mut child, &input, false, stop)?;
            fs::create_dir(destination).map_err(|error| static_io(&input, error))?;
            pending.push((child, path, children.into_iter()));
        } else {
            let file = parent
                .open_file(&name)
                .map_err(|error| static_io(&input, error))?;
            copy_static_file(file, &destination).map_err(|error| static_io(&input, error))?;
            if missing_module.is_some_and(|(_, module)| module == path) {
                missing_module = None;
            }
        }
    }
    if let Some((module, _)) = missing_module {
        return Err(DeliveryError::MissingWebBootModule(module.to_owned()));
    }
    Ok(())
}

fn copy_static_file(mut source: fs::File, destination: &Path) -> io::Result<()> {
    let mut destination = fs::File::create_new(destination)?;
    io::copy(&mut source, &mut destination)?;
    Ok(())
}

fn static_children(
    directory: &mut SourceDirectory,
    path: &Path,
    at_root: bool,
    stop: &mut impl FnMut() -> bool,
) -> Result<Vec<(String, bool)>, DeliveryError> {
    check_stop(stop)?;
    let mut children = BTreeMap::new();
    for entry in directory
        .read_dir()
        .map_err(|error| static_io(path, error))?
    {
        check_stop(stop)?;
        let name = entry.name.into_string().map_err(|name| {
            invalid_static_path(path.join(name), "use a portable name without a leading dot")
        })?;
        if !is_web_static_path(&name) {
            return Err(invalid_static_path(
                path.join(&name),
                "use a portable name without a leading dot",
            ));
        }
        let folded = name.to_lowercase();
        if at_root && RESERVED.contains(&folded.as_str()) {
            return Err(invalid_static_path(
                path.join(&name),
                "the name is reserved for the engine bundle",
            ));
        }
        match children.entry(folded) {
            Entry::Vacant(child) => child.insert((name, entry.is_dir)),
            Entry::Occupied(child) => {
                let (first, _) = child.get();
                return Err(invalid_static_path(
                    path.join(&name),
                    format!("sibling entries '{first}' and '{name}' collide when ignoring case"),
                ));
            }
        };
    }
    Ok(children.into_values().collect())
}

fn static_io(path: &Path, source: io::Error) -> DeliveryError {
    DeliveryError::WebStatic {
        path: path.to_owned(),
        source,
    }
}

fn invalid_static_path(path: PathBuf, message: impl Into<String>) -> DeliveryError {
    DeliveryError::WebStatic {
        path,
        source: io::Error::new(io::ErrorKind::InvalidInput, message.into()),
    }
}

fn game_page(title: &str, boot_module: Option<&str>) -> String {
    let html = include_str!("web/index.html").replace("{game_title}", &escape_html(title));
    if let Some(module) = boot_module {
        html.replacen(
            "  <title>",
            &format!(
                "  <meta name=\"nara-boot-module\" content=\"{}\" />\n  <title>",
                escape_html(module)
            ),
            1,
        )
    } else {
        html
    }
}

fn escape_html(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for ch in value.chars().filter(|ch| !ch.is_control()) {
        match ch {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&#39;"),
            _ => escaped.push(ch),
        }
    }
    escaped
}

fn check_target(
    project: &Path,
    stop: &mut impl FnMut() -> bool,
    emit: &mut impl FnMut(BuildEvent),
) -> Result<(), DeliveryError> {
    let rustc = rustc_executable().map_err(|source| DeliveryError::WebToolIo {
        tool: "rustc",
        source,
    })?;
    let output = capture_tool(
        "rustc",
        project,
        &rustc,
        &[
            "--print=target-libdir".into(),
            format!("--target={TARGET}").into(),
        ],
        stop,
        emit,
    )?;
    let libdir = output
        .strip_suffix(b"\r\n")
        .or_else(|| output.strip_suffix(b"\n"))
        .unwrap_or(&output);
    #[cfg(unix)]
    let libdir = <OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(libdir);
    #[cfg(not(unix))]
    let libdir = std::str::from_utf8(libdir).map_err(|error| DeliveryError::WebToolIo {
        tool: "rustc",
        source: io::Error::new(io::ErrorKind::InvalidData, error),
    })?;
    let has_std = fs::read_dir(libdir).is_ok_and(|mut entries| {
        entries.any(|entry| {
            entry.is_ok_and(|entry| {
                let name = entry.file_name();
                let name = name.as_encoded_bytes();
                name.starts_with(b"libstd-") && name.ends_with(b".rlib")
            })
        })
    });
    if !has_std {
        return Err(DeliveryError::MissingWebTarget);
    }
    Ok(())
}

fn rustc_executable() -> io::Result<PathBuf> {
    if let Some(rustc) = env::var_os("RUSTC").or_else(|| env::var_os("CARGO_BUILD_RUSTC")) {
        return program_path(&rustc);
    }
    let sibling = cargo_executable()
        .ok()
        .map(|cargo| cargo.with_file_name(if cfg!(windows) { "rustc.exe" } else { "rustc" }));
    sibling
        .filter(|path| path.is_file())
        .map_or_else(|| program_path(OsStr::new("rustc")), Ok)
}

fn dependency_version(
    request: &BuildRequest<'_>,
    stop: &mut impl FnMut() -> bool,
    emit: &mut impl FnMut(BuildEvent),
) -> Result<String, DeliveryError> {
    let project = request.project_dir;
    let manifest = request.canonical_manifest(project)?;
    let cargo = cargo_executable().map_err(|source| DeliveryError::WebToolIo {
        tool: "cargo tree",
        source,
    })?;
    let mut arguments = [
        "tree",
        "--edges=normal,no-proc-macro",
        "--prefix=none",
        "--format={p}",
        "--color=never",
        "--manifest-path",
    ]
    .map(OsString::from)
    .to_vec();
    arguments.push(manifest.into_os_string());
    arguments.push(format!("--package={}", request.package).into());
    arguments.push(format!("--target={TARGET}").into());
    request.append_feature_arguments(&mut arguments);
    let output = capture_tool("cargo tree", project, &cargo, &arguments, stop, emit)?;
    resolved_bindgen_version(&String::from_utf8_lossy(&output)).map(str::to_owned)
}

fn resolved_bindgen_version(output: &str) -> Result<&str, DeliveryError> {
    let versions: BTreeSet<_> = output
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_ascii_whitespace();
            if fields.next()? != "wasm-bindgen" {
                return None;
            }
            fields.next()?.strip_prefix('v')
        })
        .collect();
    if let Some(&version) = versions.first()
        && versions.len() == 1
    {
        return Ok(version);
    }
    let found = if versions.is_empty() {
        "none".to_owned()
    } else {
        versions.into_iter().collect::<Vec<_>>().join(", ")
    };
    Err(DeliveryError::WasmBindgenDependency { found })
}

fn find_bindgen(
    project: &Path,
    required: String,
    stop: &mut impl FnMut() -> bool,
    emit: &mut impl FnMut(BuildEvent),
) -> Result<PathBuf, DeliveryError> {
    let bindgen = match program_path(OsStr::new("wasm-bindgen")) {
        Ok(path) => path,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err(DeliveryError::MissingWasmBindgen { required });
        }
        Err(source) => {
            return Err(DeliveryError::WebToolIo {
                tool: "wasm-bindgen",
                source,
            });
        }
    };
    let output = capture_tool(
        "wasm-bindgen --version",
        project,
        &bindgen,
        &["--version".into()],
        stop,
        emit,
    )?;
    let installed = String::from_utf8_lossy(&output);
    let installed = installed.trim();
    if installed.strip_prefix("wasm-bindgen ") != Some(required.as_str()) {
        return Err(DeliveryError::WasmBindgenVersion {
            required,
            installed: installed.to_owned(),
        });
    }
    Ok(bindgen)
}

fn capture_tool(
    tool: &'static str,
    project: &Path,
    executable: &Path,
    arguments: &[OsString],
    stop: &mut impl FnMut() -> bool,
    emit: &mut impl FnMut(BuildEvent),
) -> Result<Vec<u8>, DeliveryError> {
    wait_for_tool(tool, stop, |stop| {
        capture_stdout(
            project,
            executable,
            arguments,
            8 * 1024 * 1024,
            stop,
            |line| {
                emit(BuildEvent::Output(line));
            },
        )
    })
}

fn wait_for_tool<T>(
    tool: &'static str,
    stop: &mut impl FnMut() -> bool,
    wait: impl FnOnce(&mut dyn FnMut() -> bool) -> io::Result<(ExitStatus, T)>,
) -> Result<T, DeliveryError> {
    check_stop(stop)?;
    let mut interrupted = false;
    let result = wait(&mut || {
        interrupted = interrupted || stop();
        interrupted
    });
    if interrupted || stop() {
        return Err(DeliveryError::Interrupted);
    }
    let (status, output) = result.map_err(|source| DeliveryError::WebToolIo { tool, source })?;
    if !status.success() {
        return Err(DeliveryError::WebToolFailed { tool, status });
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn game_title_is_escaped_in_text_and_attributes() {
        let html = game_page("</title><script>alert(1)</script> \"&'\u{0}\n", None);
        let escaped = "&lt;/title&gt;&lt;script&gt;alert(1)&lt;/script&gt; &quot;&amp;&#39;";
        assert!(html.contains(&format!("<title>{escaped}</title>")));
        assert!(html.contains(&format!("aria-label=\"{escaped}\"")));
        assert!(!html.contains("<script>alert(1)</script>"));
        assert!(!html.contains("nara-boot-module"));
    }

    #[test]
    fn game_page_escapes_the_boot_module_attribute() {
        let html = game_page("Fixture", Some("./scripts/a\"&'<>.js"));
        assert!(html.contains(
            r#"<meta name="nara-boot-module" content="./scripts/a&quot;&amp;&#39;&lt;&gt;.js" />"#
        ));
    }

    #[test]
    fn web_static_files_reject_links_in_the_directory_path_and_contents() {
        #[cfg(unix)]
        use std::os::unix::fs::{symlink as symlink_dir, symlink as symlink_file};
        #[cfg(windows)]
        use std::os::windows::fs::{symlink_dir, symlink_file};

        let root = tempfile::tempdir().unwrap();
        let project = root.path();
        let staging = project.join("staging");
        fs::create_dir(&staging).unwrap();
        fs::create_dir_all(project.join("web/publish")).unwrap();
        fs::write(project.join("guest.js"), "export {};").unwrap();
        match symlink_dir(project.join("web"), project.join("linked-web")) {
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
            project.join("guest.js"),
            project.join("web/publish/linked.js"),
        )
        .unwrap();
        for (directory, link) in [
            ("linked-web/publish", "linked-web"),
            ("web/publish", "linked.js"),
        ] {
            let error =
                stage_static_files(project, &staging, directory, None, &mut || false).unwrap_err();
            assert!(
                matches!(
                    &error,
                    DeliveryError::WebStatic { path, source }
                        if path.ends_with(link) && source.to_string().contains("link")
                ),
                "{error}"
            );
        }
        assert!(fs::read_dir(staging).unwrap().next().is_none());
    }

    #[test]
    fn static_walk_keeps_the_open_directory_when_its_path_is_replaced() {
        let root = tempfile::tempdir().unwrap();
        let project = root.path();
        let staging = project.join("staging");
        let source = project.join("static");
        let moved = project.join("moved");
        let replacement = project.join("replacement");
        fs::create_dir(&staging).unwrap();
        fs::create_dir_all(source.join("nested")).unwrap();
        fs::create_dir_all(replacement.join("nested")).unwrap();
        fs::write(source.join("nested/data.bin"), b"opened directory").unwrap();
        fs::write(replacement.join("nested/data.bin"), b"replacement").unwrap();

        let mut swapped = false;
        stage_static_files(project, &staging, "static", None, &mut || {
            if !swapped {
                // The first stop check runs with the source open just before enumeration.
                fs::rename(&source, &moved).unwrap();
                fs::rename(&replacement, &source).unwrap();
                swapped = true;
            }
            false
        })
        .unwrap();
        assert!(swapped);
        assert_eq!(
            fs::read(staging.join("nested/data.bin")).unwrap(),
            b"opened directory"
        );
    }

    #[test]
    fn static_copy_reads_the_file_it_already_opened() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("data.bin");
        fs::write(&path, b"opened file").unwrap();
        let directory = SourceDirectory::open_root(root.path()).unwrap();
        let file = directory.open_file("data.bin").unwrap();
        fs::rename(&path, root.path().join("moved.bin")).unwrap();
        fs::write(&path, b"replacement").unwrap();

        let destination = root.path().join("copy.bin");
        copy_static_file(file, &destination).unwrap();
        assert_eq!(fs::read(destination).unwrap(), b"opened file");
    }

    #[test]
    fn static_walk_rejects_staging_inside_the_source() {
        let root = tempfile::tempdir().unwrap();
        let project = root.path();
        let staging = project.join("static/nested/staging");
        fs::create_dir_all(&staging).unwrap();
        let error =
            stage_static_files(project, &staging, "static", None, &mut || false).unwrap_err();
        assert!(
            error.to_string().contains("outside web_static_dir"),
            "{error}"
        );

        #[cfg(unix)]
        {
            let alias = project.join("alias");
            std::os::unix::fs::symlink(project.join("static/nested"), &alias).unwrap();
            let error =
                stage_static_files(project, &alias.join("staging"), "static", None, &mut || {
                    false
                })
                .unwrap_err();
            assert!(
                error.to_string().contains("outside web_static_dir"),
                "{error}"
            );
        }
    }

    #[test]
    fn static_walk_checks_sibling_names_in_nested_directories() {
        let root = tempfile::tempdir().unwrap();
        let project = root.path();
        let staging = project.join("staging");
        let nested = project.join("static/nested");
        fs::create_dir(&staging).unwrap();
        fs::create_dir_all(&nested).unwrap();
        // This pair folds together in Nara even on case-insensitive NTFS.
        let file = "\u{130}mage";
        let directory = "i\u{307}mage";
        fs::write(nested.join(file), b"file").unwrap();
        match fs::create_dir(nested.join(directory)) {
            Ok(()) => (),
            // Some filesystems normalize this pair and already enforce the invariant.
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => return,
            Err(error) => panic!("could not create collision fixture: {error}"),
        }

        let error =
            stage_static_files(project, &staging, "static", None, &mut || false).unwrap_err();
        let message = error.to_string();
        assert!(message.contains("collide when ignoring case"), "{message}");
        assert!(
            message.contains(file) && message.contains(directory),
            "{message}"
        );
        assert!(!staging.join("nested").exists());
    }

    #[test]
    fn recognizes_the_resolved_package_among_similarly_named_dependencies() {
        let tree = "\
demo v0.1.0 (local path)
wasm-bindgen-futures v0.4.79
wasm-bindgen v0.2.129
wasm-bindgen-macro v0.2.129
wasm-bindgen v0.2.129 (local path) (*)
";
        assert_eq!(resolved_bindgen_version(tree).unwrap(), "0.2.129");
    }

    #[test]
    fn reports_missing_or_conflicting_web_dependency_versions() {
        for (tree, expected) in [
            ("wasm-bindgen-futures v0.4.79", "none"),
            (
                "wasm-bindgen v0.2.130\nwasm-bindgen v0.2.129",
                "0.2.129, 0.2.130",
            ),
        ] {
            assert!(matches!(
                resolved_bindgen_version(tree),
                Err(DeliveryError::WasmBindgenDependency { found }) if found == expected
            ));
        }
    }

    #[test]
    fn a_transient_stop_request_remains_an_interruption() {
        let mut polls = 0;
        let result = wait_for_tool(
            "test tool",
            &mut || {
                polls += 1;
                polls == 2
            },
            |stop| {
                assert!(stop());
                Ok((ExitStatus::default(), ()))
            },
        );
        assert!(matches!(result, Err(DeliveryError::Interrupted)));
    }
}
