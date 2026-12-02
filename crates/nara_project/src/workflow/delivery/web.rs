use std::{
    collections::BTreeSet,
    env,
    ffi::{OsStr, OsString},
    fs, io,
    path::{Path, PathBuf},
    process::ExitStatus,
};

use crate::play::{
    BuildEvent, BuildRequest, ProjectTrust, build_interruptible, capture_stdout, cargo_executable,
    program_path, run_tool,
};

use super::{DeliveryError, check_stop};

pub(super) const TARGET: &str = "wasm32-unknown-unknown";
pub(super) const GAME_WASM: &str = "game_bg.wasm";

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
    for name in ["game.js", GAME_WASM] {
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

pub(super) fn write_page(staging: &Path, title: &str) -> io::Result<()> {
    fs::write(staging.join("index.html"), game_page(title))?;
    fs::write(staging.join("boot.js"), include_str!("web/boot.js"))?;
    fs::write(staging.join("style.css"), include_str!("web/style.css"))
}

fn game_page(title: &str) -> String {
    let mut escaped = String::with_capacity(title.len());
    for ch in title.chars().filter(|ch| !ch.is_control()) {
        match ch {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&#39;"),
            _ => escaped.push(ch),
        }
    }
    include_str!("web/index.html").replace("{game_title}", &escaped)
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
        let html = game_page("</title><script>alert(1)</script> \"&'\u{0}\n");
        let escaped = "&lt;/title&gt;&lt;script&gt;alert(1)&lt;/script&gt; &quot;&amp;&#39;";
        assert!(html.contains(&format!("<title>{escaped}</title>")));
        assert!(html.contains(&format!("aria-label=\"{escaped}\"")));
        assert!(!html.contains("<script>alert(1)</script>"));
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
