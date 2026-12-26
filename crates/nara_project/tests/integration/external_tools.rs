use nara_asset::{AssetMeta, AssetSourcePath, ImportContext, NpakEntryKind, cooked::NpakArchive};
use nara_cook::{
    delivery::{DeliveryError, cook_project},
    external_importer::{ExternalImporterBridge, ExternalToolError},
    process::ToolWaitError,
};
use nara_dev_protocol::external_tool::*;
use nara_project::workflow::{
    AuthoringSession, ProjectTrust, diagnostics::Diagnostic, external_importers,
};
use std::{fs, path::Path, process::Command};

const ID: &str = "0193a100-1111-7000-8000-000000000001";
fn spec(root: &Path) -> ExternalToolSpec {
    ExternalToolSpec {
        tool_id: "studio.dialogue".into(),
        executable: format!("helper{}", std::env::consts::EXE_SUFFIX).into(),
        args: vec![root.display().to_string(), "ok".into()],
        extensions: vec!["dialogue".into()],
        version: "v1".into(),
        content_digest: None,
        timeout_ms: 10_000,
        max_stdout_bytes: 8192,
        max_stderr_bytes: 8192,
    }
}
fn manifest(root: &Path, spec: &ExternalToolSpec) {
    let tool = toml::to_string(spec).unwrap();
    let contents = format!(
        r#"[project]
name = 'Dialogue'
version = '0.1.0'
[delivery]
assets = ['{ID}']
[plugins.unrelated]
keep = 42
[[plugins.external_importers.tools]]
{tool}"#
    );
    fs::write(root.join("nara.toml"), contents).unwrap();
}
fn response(root: &Path, path: &str, fingerprint: &str) {
    let reply = ExternalImporterResponse {
        protocol_version: EXTERNAL_IMPORTER_PROTOCOL_VERSION,
        status: ExternalToolStatus::Ok,
        products: vec![ExternalProducedProduct {
            path: path.into(),
            kind: "studio.dialogue.v1".into(),
            name: None,
            product_dependencies: vec![],
            compression: ExternalProductCompression::Auto,
        }],
        dependencies: vec![],
        diagnostics: vec![ExternalToolDiagnostic {
            level: ExternalDiagnosticLevel::Warning,
            code: "studio.line".into(),
            message: "check length".into(),
        }],
        tool_fingerprint: fingerprint.into(),
    };
    fs::write(root.join("response"), serde_json::to_vec(&reply).unwrap()).unwrap();
}
fn calls(root: &Path) -> usize {
    let log = root.join("calls");
    let file = fs::File::open(root.join("active.lock")).unwrap();
    file.try_lock()
        .expect("the child must be reaped before returning");
    let paths = fs::read_to_string(log).unwrap();
    for path in paths.lines() {
        assert!(!Path::new(path).exists(), "work directory leaked: {path}");
    }
    paths.lines().count()
}
fn compile(root: &Path, spec: &ExternalToolSpec) {
    let result = Command::new("rustc")
        .args([
            "--edition=2024",
            "tests/integration/external_tools/helper.rs",
            "-o",
        ])
        .arg(root.join(&spec.executable))
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
}
fn project(root: &Path) -> ExternalToolSpec {
    let spec = spec(root);
    fs::create_dir(root.join("assets")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='story'\nversion='0.1.0'\n",
    )
    .unwrap();
    fs::write(root.join("assets/story.dialogue"), b"Welcome!").unwrap();
    fs::write(
        root.join("assets/story.dialogue.meta"),
        format!(r#"AssetMeta(id:"{ID}",importer:"studio.dialogue",settings:())"#),
    )
    .unwrap();
    manifest(root, &spec);
    response(root, "result.bin", "v1");
    spec
}
#[test]
fn trust_precedes_tool_lookup_and_plugin_settings_cannot_elevate() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let spec = project(root);
    assert!(matches!(
        ExternalImporterBridge::new(root, &spec, ProjectTrust::Untrusted),
        Err(ExternalToolError::UntrustedExternalTool)
    ));
    let error = AuthoringSession::open(root).err().unwrap();
    assert_eq!(
        Diagnostic::from(&error).code,
        "nara.manifest.untrusted_external_tool"
    );
    let mut contents = fs::read_to_string(root.join("nara.toml")).unwrap();
    contents.push_str("trusted=true\n");
    fs::write(root.join("nara.toml"), contents).unwrap();
    assert!(AuthoringSession::open_with_trust(root, ProjectTrust::Trusted).is_err());
    assert!(!root.join("calls").exists());
}
#[test]
fn real_tool_cooks_caches_invalidates_and_cancels() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let mut spec = project(root);
    compile(root, &spec);
    fs::write(root.join("assets/words.bin"), b"alpha").unwrap();
    fs::write(
        root.join("assets/words.bin.meta"),
        r#"AssetMeta(id:"0193a100-1111-7000-8000-000000000002",importer:"nara.raw",settings:())"#,
    )
    .unwrap();
    let mut reply =
        ExternalImporterResponse::read_json(fs::File::open(root.join("response")).unwrap(), 8192)
            .unwrap();
    reply.dependencies.push("words.bin".into());
    fs::write(root.join("response"), reply.to_json().unwrap()).unwrap();
    let cook = |trust| cook_project(root, trust, || false, |_| {});
    assert!(cook(ProjectTrust::Untrusted).is_err());
    assert!(!root.join("calls").exists());
    let session = AuthoringSession::open_with_trust(root, ProjectTrust::Trusted).unwrap();
    assert_eq!(
        external_importers(session.manifest()).unwrap(),
        [spec.clone()]
    );
    assert_eq!(
        session.manifest().plugins["unrelated"]["keep"].as_integer(),
        Some(42)
    );
    assert_eq!(
        session
            .importers()
            .importer_for_path(&AssetSourcePath::new("assets/STORY.DIALOGUE").unwrap()),
        Some("studio.dialogue")
    );
    let first = cook(ProjectTrust::Trusted).unwrap();
    assert_eq!(
        (first.cache_hits, first.cache_misses, calls(root)),
        (0, 1, 1)
    );
    assert!(first.diagnostics.iter().any(|d| d.code == "studio.line"));
    let request =
        ExternalImporterRequest::read_json(fs::File::open(root.join("request")).unwrap(), 8192)
            .unwrap();
    assert_eq!(request.tool_id, spec.tool_id);
    assert_eq!(request.asset_id, ID);
    assert!(request.meta_ron.unwrap().contains("studio.dialogue"));
    assert!(!request.output_dir.exists());
    let archive = NpakArchive::open(&first.archive).unwrap();
    assert_eq!(
        archive
            .read_kind(
                ID.parse().unwrap(),
                NpakEntryKind::custom("studio.dialogue.v1").unwrap()
            )
            .unwrap(),
        b"Welcome!"
    );
    drop(archive);
    assert!(
        fs::read_dir(nara_core::ProjectWorkspaceLayout::new(root).import_cache_dir())
            .unwrap()
            .flatten()
            .any(|entry| fs::read(entry.path()).is_ok_and(|b| b.starts_with(b"NIC1")))
    );
    let warm = cook(ProjectTrust::Trusted).unwrap();
    assert_eq!((warm.cache_hits, warm.cache_misses, calls(root)), (1, 0, 1));
    spec.version = "v2".into();
    manifest(root, &spec);
    reply.tool_fingerprint = "v2".into();
    fs::write(root.join("response"), reply.to_json().unwrap()).unwrap();
    assert_eq!(cook(ProjectTrust::Trusted).unwrap().cache_misses, 1);
    assert_eq!(calls(root), 2);
    let digest = blake3::hash(&fs::read(root.join(&spec.executable)).unwrap())
        .to_hex()
        .to_string();
    spec.content_digest = Some(digest.clone());
    manifest(root, &spec);
    reply.tool_fingerprint = digest;
    fs::write(root.join("response"), reply.to_json().unwrap()).unwrap();
    assert_eq!(cook(ProjectTrust::Trusted).unwrap().cache_misses, 1);
    assert_eq!(calls(root), 3);
    fs::write(root.join("assets/words.bin"), b"bravo").unwrap();
    assert_eq!(cook(ProjectTrust::Trusted).unwrap().cache_misses, 1);
    assert_eq!(calls(root), 4);
    assert_eq!(cook(ProjectTrust::Trusted).unwrap().cache_hits, 1);
    assert_eq!(calls(root), 4);
    spec.args[1] = "hang".into();
    manifest(root, &spec);
    let result = cook_project(
        root,
        ProjectTrust::Trusted,
        || fs::read_to_string(root.join("calls")).is_ok_and(|s| s.lines().count() == 5),
        |_| {},
    );
    assert!(
        matches!(result, Err(DeliveryError::Interrupted)),
        "{result:?}"
    );
    assert_eq!(calls(root), 5);
}
#[test]
fn real_tool_rejects_invalid_or_stale_build_identity_before_collecting_products() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let mut spec = project(root);
    compile(root, &spec);
    let meta = AssetMeta::from_ron(format!(
        r#"AssetMeta(id:"{ID}",importer:"studio.dialogue",settings:())"#,
    ))
    .unwrap();
    let context = ImportContext::new(&meta, "host");
    for (i, (digest, reported)) in [
        (None, ""),
        (None, "v1\n"),
        (None, "V1"),
        (Some("revision-3"), "v1"),
        (Some("revision-3"), "revision-2"),
    ]
    .into_iter()
    .enumerate()
    {
        spec.content_digest = digest.map(str::to_owned);
        response(root, "missing.bin", reported);
        let tool = ExternalImporterBridge::new(root, &spec, ProjectTrust::Trusted).unwrap();
        let result = tool.import_checked(b"input", &context);
        assert!(
            matches!(result, Err(ExternalToolError::Invalid(ref reason)) if reason.contains("tool_fingerprint")),
            "{result:?}"
        );
        assert!(tool.diagnostics().is_empty());
        assert_eq!(calls(root), i + 1);
    }
}

#[test]
fn real_tool_bounds_pipes_reaps_and_confines_products() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let mut spec = project(root);
    compile(root, &spec);
    let meta = AssetMeta::from_ron(format!(
        r#"AssetMeta(id:"{ID}",importer:"studio.dialogue",settings:"{}")"#,
        "x".repeat(55_000)
    ))
    .unwrap();
    let context = ImportContext::new(&meta, "host");
    for (i, (mode, path)) in [
        ("stdout", "result.bin"),
        ("stderr", "result.bin"),
        ("hang", "result.bin"),
        ("exit", "result.bin"),
        ("escape", "../escape.bin"),
        ("hardlink", "link.bin"),
        #[cfg(unix)]
        ("symlink", "link/source"),
        ("duplex", "result.bin"),
    ]
    .into_iter()
    .enumerate()
    {
        spec.args[1] = mode.into();
        spec.timeout_ms = if mode == "hang" { 1000 } else { 10_000 };
        if mode == "duplex" {
            spec.max_stderr_bytes = 256 * 1024;
        }
        response(root, path, "v1");
        let tool = ExternalImporterBridge::new(root, &spec, ProjectTrust::Trusted).unwrap();
        let result = tool.import_checked(b"input", &context);
        match mode {
            "hang" => assert!(
                matches!(
                    result,
                    Err(ExternalToolError::Process(ToolWaitError::TimedOut))
                ),
                "{result:?}"
            ),
            "exit" => assert!(
                matches!(result,Err(ExternalToolError::Exit {ref stderr,..}) if stderr.contains("deliberate failure")),
                "{result:?}"
            ),
            "stdout" | "stderr" => assert!(
                matches!(result,Err(ExternalToolError::Process(ToolWaitError::Io(ref e))) if e.kind()==std::io::ErrorKind::FileTooLarge),
                "{result:?}"
            ),
            "duplex" => assert_eq!(result.unwrap().primary().bytes, b"input"),
            _ => assert!(result.is_err(), "{mode} escaped confinement"),
        }
        assert_eq!(calls(root), i + 1);
    }
}
