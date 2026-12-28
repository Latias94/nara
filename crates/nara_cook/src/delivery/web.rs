use std::{
    collections::BTreeSet,
    ffi::{OsStr, OsString},
    fs, io,
    path::{Path, PathBuf},
    process::ExitStatus,
};

use nara_asset::cooked::ASSET_BUILD_MANIFEST;
use nara_asset::source::SourceDirectory;

use nara_manifest::ProjectDelivery;

use crate::{
    cargo::{
        BuildDiagnostic, BuildEvent, BuildRequest, build_interruptible_in_profile,
        cargo_executable, program_path, rustc_executable,
    },
    process::{ProjectTrust, capture_stdout, run_tool},
};

use super::{
    DeliveryError, GAME_ARCHIVE, PSO_MANIFEST, PSO_MANIFEST_COOKED, check_export_stop,
    static_files::StaticFiles,
};

mod wasm;

// Bound generated glue and HTML independently from the much larger linked module.
const MAX_JS_BYTES: usize = 16 * 1024 * 1024;
const MAX_HTML_BYTES: usize = 4 * 1024 * 1024;
const MAX_WASM_BYTES: usize = 512 * 1024 * 1024;

fn read_text(path: &Path, limit: usize) -> io::Result<String> {
    let bytes = nara_core::vfs::read_bounded(&mut nara_core::vfs::open_regular(path)?, limit)?;
    String::from_utf8(bytes).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

const WASM_PROFILE: &str = "wasm-release";

fn web_cargo_profile(manifest: &toml::Value) -> Option<&'static str> {
    manifest
        .get("profile")?
        .get(WASM_PROFILE)
        .map(|_| WASM_PROFILE)
}

fn build_profile(
    workspace: &Path,
    package: &str,
    emit: &mut impl FnMut(BuildEvent),
) -> Result<Option<&'static str>, DeliveryError> {
    let manifest_path = workspace.join("Cargo.toml");
    let manifest: toml::Value = toml::from_str(&read_text(
        &manifest_path,
        nara_manifest::MANIFEST_BYTE_LIMIT as usize,
    )?)
    .map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{}: {error}", manifest_path.display()),
        )
    })?;
    let profile = web_cargo_profile(&manifest);
    if profile.is_none() {
        emit(BuildEvent::Diagnostic {
            package_id: package.to_owned(),
            diagnostic: BuildDiagnostic {
                level: "warning".into(),
                message: "The Cargo workspace has no [profile.wasm-release]. Using the release profile for web export.".into(),
                code: Some("wasm_release_profile_missing".into()),
                rendered: None,
                spans: Vec::new(),
                children: Vec::new(),
            },
        });
    }
    Ok(profile)
}

pub(super) const TARGET: &str = "wasm32-unknown-unknown";
pub(super) const GAME_WASM: &str = "game_bg.wasm";
const GAME_JS: &str = "game.js";
const STARTUP: &str = "nara_segmented_start";
const RESERVED: &[&str] = &[
    "index.html",
    "boot.js",
    "style.css",
    GAME_JS,
    GAME_WASM,
    wasm::BROTLI_WASM,
    wasm::GZIP_WASM,
    GAME_ARCHIVE,
    ASSET_BUILD_MANIFEST,
    PSO_MANIFEST,
    PSO_MANIFEST_COOKED,
    "packs",
    "package.json",
    "snippets",
];

pub(super) fn prepare_publication(staging: &Path) -> io::Result<()> {
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt as _;

    // Walk the final tree, including files created by bindgen and static staging.
    // Parents precede their children, so reversing the list flushes the root last.
    let mut dirs = vec![staging.to_owned()];
    let mut files = Vec::new();
    let mut index = 0;
    while index < dirs.len() {
        for entry in fs::read_dir(&dirs[index])? {
            let path = entry?.path();
            let metadata = fs::symlink_metadata(&path)?;
            if nara_core::fs::is_link(&metadata) || !(metadata.is_dir() || metadata.is_file()) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("unexpected web bundle entry at {}", path.display()),
                ));
            }
            if metadata.is_dir() {
                dirs.push(path);
            } else {
                files.push(path);
            }
        }
        index += 1;
    }
    #[cfg(unix)]
    {
        for file in &files {
            fs::set_permissions(file, fs::Permissions::from_mode(0o644))?;
        }
        for dir in dirs.iter().rev() {
            fs::set_permissions(dir, fs::Permissions::from_mode(0o755))?;
        }
    }
    for file in files {
        nara_core::vfs::sync_file_path(&file)?;
    }
    for dir in dirs.iter().rev() {
        SourceDirectory::open_root(dir)?.sync_entries()?;
    }
    Ok(())
}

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
    workspace: &Path,
    trust: ProjectTrust,
    stop: &mut impl FnMut() -> bool,
    emit: &mut impl FnMut(BuildEvent),
) -> Result<(wasm::StagedWasm, Vec<String>), DeliveryError> {
    let project = request.project_dir;
    let profile = build_profile(workspace, request.package, emit)?;
    let artifact = build_interruptible_in_profile(
        request,
        profile,
        // Keep the feature metadata for wasm-bindgen when the profile strips symbols.
        &["-Clink-arg=--keep-section=target_features"],
        trust,
        &mut *stop,
        &mut *emit,
    )?;
    let executable = artifact.executable;
    if executable.extension() != Some(OsStr::new("wasm")) {
        return Err(DeliveryError::InvalidWasmArtifact(executable));
    }
    let optimizer = wasm::resolve_optimizer()?;
    let arguments = wasm::bindgen_arguments(&executable, staging, optimizer.is_some());
    wait_for_tool("wasm-bindgen", stop, |stop| {
        let status = run_tool(project, bindgen, &arguments, stop, |line| {
            emit(BuildEvent::Output(line));
        })?;
        Ok((status, ()))
    })?;
    check_export_stop(stop)?;
    for name in [GAME_JS, GAME_WASM] {
        wasm::artifact_size(&staging.join(name))?;
    }
    if optimizer.is_none() {
        let level = artifact.opt_level.as_deref().unwrap_or("unknown");
        emit(BuildEvent::Diagnostic {
            package_id: request.package.to_owned(),
            diagnostic: BuildDiagnostic {
                level: "warning".into(),
                message: format!(
                    "wasm-opt was not found on PATH. Exporting stripped wasm-bindgen output (Cargo opt-level {level}). Set NARA_WASM_OPT to use a specific optimizer."
                ),
                code: Some("wasm_opt_missing".into()),
                rendered: None,
                spans: Vec::new(),
                children: Vec::new(),
            },
        });
    }
    let staged = wasm::stage(project, staging, optimizer.as_deref(), stop, emit)?;
    Ok((staged, artifact.features))
}

fn validate_startup(staging: &Path) -> Result<Vec<u8>, DeliveryError> {
    let path = staging.join(GAME_JS);
    let js = read_text(&path, MAX_JS_BYTES)?;
    // wasm-bindgen's --target web emits a top-level wrapper and a default initializer.
    let declaration = format!("export function {STARTUP}(");
    if !js.lines().any(|line| line.starts_with(&declaration)) {
        return Err(DeliveryError::MissingWebEntryPoint {
            path,
            entry: STARTUP,
        });
    }
    if !js.lines().any(|line| {
        matches!(
            line.trim_end(),
            "export { initSync, __wbg_init as default };" | "export default __wbg_init;"
        )
    }) {
        return Err(DeliveryError::MissingWebEntryPoint {
            path,
            entry: "the default wasm-bindgen initializer",
        });
    }

    let path = staging.join(GAME_WASM);
    let bytes =
        nara_core::vfs::read_bounded(&mut nara_core::vfs::open_regular(&path)?, MAX_WASM_BYTES)?;
    validate_wasm(path, &bytes)?;
    Ok(bytes)
}

fn validate_wasm(path: PathBuf, bytes: &[u8]) -> Result<(), DeliveryError> {
    use wasmparser::{ExternalKind, Parser, Payload, Validator};
    let invalid = |error: wasmparser::BinaryReaderError| DeliveryError::InvalidWebBundle {
        path: path.clone(),
        message: error.to_string(),
    };
    Validator::new().validate_all(bytes).map_err(invalid)?;
    for payload in Parser::new(0).parse_all(bytes) {
        if let Payload::ExportSection(exports) = payload.map_err(invalid)? {
            for export in exports {
                let export = export.map_err(invalid)?;
                if export.name == STARTUP && export.kind == ExternalKind::Func {
                    return Ok(());
                }
            }
        }
    }
    Err(DeliveryError::MissingWebEntryPoint {
        path,
        entry: STARTUP,
    })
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
    check_export_stop(stop)?;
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
    let kind = StaticFiles::Web;
    let mut source = project.to_owned();
    let mut root = SourceDirectory::open_root(project).map_err(|error| kind.io(project, error))?;
    for part in directory.split('/') {
        source.push(part);
        root = root
            .open_dir(part)
            .map_err(|error| kind.io(&source, error))?;
    }
    kind.ensure_outside(&root, &source, staging)?;

    let mut missing_module = boot_module.map(|module| {
        let path = module.strip_prefix("./").unwrap_or(module);
        (module, Path::new(path))
    });
    kind.copy_directory(root, &source, staging, RESERVED, stop, |path| {
        if missing_module.is_some_and(|(_, module)| module == path) {
            missing_module = None;
        }
    })?;
    if let Some((module, _)) = missing_module {
        return Err(DeliveryError::MissingWebBootModule(module.to_owned()));
    }
    Ok(())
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
    arguments.push(
        nara_core::vfs::strip_verbatim_prefix(&manifest)
            .as_os_str()
            .to_owned(),
    );
    arguments.push(format!("--package={}", request.package).into());
    arguments.push(format!("--target={TARGET}").into());
    request.append_resolution_arguments(&mut arguments);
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
    check_export_stop(stop)?;
    let mut interrupted = false;
    let result = wait(&mut || {
        interrupted = interrupted || stop();
        interrupted
    });
    if interrupted || stop() {
        return Err(DeliveryError::ExportInterrupted);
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
    fn web_publication_rejects_oversized_inputs_before_parsing() {
        let root = tempfile::tempdir().unwrap();
        let oversized = |name, limit: usize| {
            fs::File::create(root.path().join(name))
                .unwrap()
                .set_len(limit as u64 + 1)
                .unwrap()
        };
        oversized("Cargo.toml", nara_manifest::MANIFEST_BYTE_LIMIT as usize);
        assert!(
            matches!(build_profile(root.path(), "game", &mut |_| {}), Err(DeliveryError::Io(e)) if e.kind()==io::ErrorKind::FileTooLarge)
        );
        oversized(GAME_JS, MAX_JS_BYTES);
        assert!(
            matches!(validate_startup(root.path()), Err(DeliveryError::Io(e)) if e.kind()==io::ErrorKind::FileTooLarge)
        );
        fs::write(
            root.path().join(GAME_JS),
            "export function nara_segmented_start() {}\nexport default __wbg_init;",
        )
        .unwrap();
        oversized(GAME_WASM, MAX_WASM_BYTES);
        assert!(
            matches!(validate_startup(root.path()), Err(DeliveryError::Io(e)) if e.kind()==io::ErrorKind::FileTooLarge)
        );
    }

    #[test]
    fn publication_visits_final_nested_web_outputs() {
        let staged = tempfile::tempdir().unwrap();
        for name in [
            "index.html",
            "boot.js",
            "style.css",
            GAME_JS,
            GAME_WASM,
            wasm::BROTLI_WASM,
            wasm::GZIP_WASM,
            "snippets/module/snippet.js",
            "packs/segment.npak",
            ASSET_BUILD_MANIFEST,
        ] {
            let path = staged.path().join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, b"published").unwrap();
        }
        prepare_publication(staged.path()).unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(staged.path(), staged.path().join("snippets/module/linked"))
                .unwrap();
            assert_eq!(
                prepare_publication(staged.path()).unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn staging_is_private_and_published_modes_are_read_only_to_others() {
        use std::os::unix::fs::PermissionsExt as _;

        let parent = tempfile::tempdir().unwrap();
        let staged = crate::process::private_tempdir_in(parent.path(), ".nara-export-").unwrap();
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(staged.path()), 0o700);
        let nested = staged.path().join("snippets");
        let file = nested.join("snippet.js");
        fs::create_dir(&nested).unwrap();
        fs::write(&file, "export {};").unwrap();
        fs::set_permissions(&nested, fs::Permissions::from_mode(0o777)).unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o666)).unwrap();

        let output = parent.path().join("site");
        prepare_publication(staged.path()).unwrap();
        nara_core::fs::publish_dir_noreplace(staged.path(), &output).unwrap();
        assert_eq!(mode(&output), 0o755);
        assert_eq!(mode(&output.join("snippets")), 0o755);
        assert_eq!(mode(&output.join("snippets/snippet.js")), 0o644);
    }

    #[test]
    fn pre_upgrade_starter_without_wasm_profile_uses_release() {
        let manifest = toml::from_str(
            "[package]\nname = 'old-game'\nversion = '0.1.0'\nedition = '2024'\n\
             [features]\ndesktop = []\n",
        )
        .unwrap();
        assert_eq!(web_cargo_profile(&manifest), None);
    }

    #[test]
    fn game_title_is_escaped_in_text_and_attributes() {
        let html = game_page("</title><script>alert(1)</script> \"&'\u{0}\n", None);
        let escaped = "&lt;/title&gt;&lt;script&gt;alert(1)&lt;/script&gt; &quot;&amp;&#39;";
        assert!(html.contains(&format!("<title>{escaped}</title>")));
        assert!(html.contains(&format!("aria-label=\"{escaped}\"")));
        assert!(
            html.contains(r#"<meta name="nara-asset-manifest" content="./assets.manifest" />"#)
        );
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
    fn static_files_cannot_claim_manifest_or_compressed_wasm_names() {
        let root = tempfile::tempdir().unwrap();
        let project = root.path();
        let staging = project.join("staging");
        fs::create_dir(&staging).unwrap();
        fs::create_dir(project.join("static")).unwrap();
        for name in [
            "ASSETS.MANIFEST",
            "PSO_MANIFEST.JSON",
            "PSO_MANIFEST.NPSO",
            "GAME_BG.WASM.BR",
            "GAME_BG.WASM.GZ",
        ] {
            let source = project.join("static").join(name);
            fs::write(&source, b"static content").unwrap();
            let error =
                stage_static_files(project, &staging, "static", None, &mut || false).unwrap_err();
            assert!(error.to_string().contains("reserved for the engine bundle"));
            assert!(!staging.join(name).exists());
            fs::remove_file(source).unwrap();
        }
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
        StaticFiles::Web
            .copy_file(file, &path, &destination, &mut || false)
            .unwrap();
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
    fn web_static_file_staging_keeps_its_name_rules_and_reports_export_cancellation() {
        use crate::diagnostics::Diagnostic;

        let root = tempfile::tempdir().unwrap();
        let project = root.path();
        fs::create_dir(project.join("static")).unwrap();
        let name = "runtime data.bin";
        fs::File::create(project.join("static").join(name))
            .unwrap()
            .set_len(256 * 1024)
            .unwrap();
        let staging = tempfile::tempdir_in(project).unwrap();
        let partial = staging.path().join(name);
        let profile = ProjectDelivery {
            web_static_dir: Some("static".into()),
            ..Default::default()
        };
        let error = stage_page(project, staging.path(), &profile, "Fixture", &mut || {
            partial.metadata().is_ok_and(|metadata| metadata.len() > 0)
        })
        .unwrap_err();
        assert!(partial.is_file());
        assert!(error.is_interrupted());
        assert_eq!(Diagnostic::from(&error).stage, "export");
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
        assert!(matches!(result, Err(DeliveryError::ExportInterrupted)));
    }
}
