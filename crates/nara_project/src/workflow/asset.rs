use super::{
    diagnostics::{Diagnostic, DiagnosticSeverity, FailureKind},
    operation::{Execution, Outcome, Report, transaction_failure},
    probe,
};
use serde_json::json;
use std::path::{Path, PathBuf};
#[cfg(feature = "delivery")]
use std::{fs, io};
#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TransactionOptions {
    pub paths: Vec<PathBuf>,
    pub dry_run: bool,
    pub overwrite: bool,
    pub settings: Option<String>,
    pub target_height: Option<f32>,
    pub editor_ipc: Option<PathBuf>,
}
#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SpriteOptions {
    pub paths: Vec<PathBuf>,
    pub output: Option<PathBuf>,
    pub dry_run: bool,
    pub overwrite: bool,
    pub cols: Option<u32>,
    pub rows: Option<u32>,
    pub cell_width: Option<u32>,
    pub cell_height: Option<u32>,
    pub alpha_islands: bool,
    pub padding: Option<u32>,
    pub extrude: Option<u32>,
    pub max_size: Option<u32>,
    pub allow_rotation: bool,
}
use probe::{
    PROBE_PROTOCOL_VERSION, PROBE_WORKER_SUBCOMMAND, ProbeLimits, ProbeRequest, ProbeStatus,
};

pub fn probe_asset(
    project: &Path,
    path: &str,
    ram: Option<u64>,
    plan: bool,
    target_height: Option<f32>,
) -> Outcome {
    probe_controlled(project, path, ram, plan, target_height, &|| false)
}
fn probe_controlled(
    project: &Path,
    path: &str,
    ram: Option<u64>,
    plan: bool,
    target_height: Option<f32>,
    stop: &dyn Fn() -> bool,
) -> Outcome {
    let Some(worker) = probe::resolve_probe_worker_executable(None) else {
        return Ok(Report::error(
            FailureKind::Tool,
            "nara.probe.worker_unavailable",
            "Install nara alongside the host or set NARA_PROBE_BIN.",
        ));
    };
    let mut limits = ProbeLimits::default();
    if let Some(bytes) = ram {
        limits.max_worker_ram_bytes = bytes;
    }
    let abs_project = std::path::absolute(project)?;
    let assets_dir = nara_cook::project::read_manifest_config(project)
        .ok()
        .map(|manifest| manifest.paths.assets);
    let resolved_target = probe::resolve_probe_target(&abs_project, path, assets_dir.as_deref());
    let target_str = resolved_target
        .to_str()
        .ok_or("asset path must be UTF-8 for the probe protocol")?
        .to_owned();
    let request = ProbeRequest {
        protocol_version: PROBE_PROTOCOL_VERSION,
        path: target_str,
        project_root: Some(
            abs_project
                .to_str()
                .ok_or("project path must be UTF-8 for the probe protocol")?
                .into(),
        ),
        limits,
    };
    let probe =
        probe::run_isolated_probe(&worker, &[PROBE_WORKER_SUBCOMMAND.into()], &request, stop);
    let mut data = json!(probe);
    if plan {
        data["plan"] = probe::build_asset_plan(&probe, target_height);
    }
    let mut report = Report::new(data);
    report.failure = match probe.status {
        ProbeStatus::Ok => None,
        ProbeStatus::InvalidInput => Some(FailureKind::Domain),
        ProbeStatus::ResourceLimit | ProbeStatus::Error => Some(FailureKind::Tool),
    };
    for d in probe.diagnostics {
        let severity = match d.severity.as_str() {
            "warning" => DiagnosticSeverity::Warning,
            "info" => DiagnosticSeverity::Info,
            _ => DiagnosticSeverity::Error,
        };
        let mut entry = Diagnostic::new(d.code, severity, "probe", d.message);
        entry.path = d.path;
        report.diagnostics.push(entry);
    }
    if let Some(breach) = probe.limit_breach
        && report.diagnostics.is_empty()
    {
        report.diagnostics.push(
            Diagnostic::error("nara.probe.resource_limit", "probe", breach.detail).at_path(path),
        );
    }
    Ok(report)
}

#[cfg(feature = "delivery")]
use nara_cook::sprite_tools::SpriteToolError;
use nara_core::fs::CanonicalPath;
#[cfg(feature = "delivery")]
use nara_core::fs::is_link_at;
use std::path::Component;

#[cfg(feature = "delivery")]
fn sprite_failure(error: &SpriteToolError) -> FailureKind {
    match error {
        SpriteToolError::InvalidRequest(_) => FailureKind::Usage,
        SpriteToolError::Io(e) if e.kind() != io::ErrorKind::AlreadyExists => FailureKind::Tool,
        _ => FailureKind::Domain,
    }
}

#[cfg(feature = "delivery")]
fn invalid_sprite_path() -> SpriteToolError {
    SpriteToolError::InvalidRequest(
        "expected UTF-8 paths inside the project without links or traversal".into(),
    )
}

#[cfg(feature = "delivery")]
fn sprite_paths(
    project: &Path,
    source: &Path,
    output: Option<&Path>,
    slice: bool,
    stop: &dyn Fn() -> bool,
) -> Result<(PathBuf, Option<PathBuf>), SpriteToolError> {
    if [project, source]
        .into_iter()
        .chain(output)
        .any(|p| p.to_str().is_none())
    {
        return Err(invalid_sprite_path());
    }
    let root = CanonicalPath::resolve_existing(project).map_err(|e| match e.kind() {
        io::ErrorKind::NotFound | io::ErrorKind::NotADirectory => invalid_sprite_path(),
        _ => e.into(),
    })?;
    if !root.metadata()?.is_dir() || root.to_str().is_none() {
        return Err(invalid_sprite_path());
    }
    let external = root.for_external_tool();
    let resolve = |path: &Path| -> Result<PathBuf, SpriteToolError> {
        let relative = if path.is_absolute() {
            path.strip_prefix(root.as_path())
                .or_else(|_| path.strip_prefix(external.as_ref()))
                .map_err(|_| invalid_sprite_path())?
        } else {
            path
        };
        let mut resolved = root.to_path_buf();
        for part in relative.components() {
            let name = match part {
                Component::CurDir => continue,
                Component::Normal(name) => name,
                _ => return Err(invalid_sprite_path()),
            };
            #[cfg(windows)]
            if name.to_string_lossy().contains(':') || name.to_string_lossy().ends_with([' ', '.'])
            {
                return Err(invalid_sprite_path());
            }
            resolved.push(name);
            match is_link_at(&resolved) {
                Ok(true) => return Err(invalid_sprite_path()),
                Ok(false) => {
                    let existing = CanonicalPath::resolve_existing(&resolved)?;
                    if !root.contains(&existing)
                        || existing.same_as(&root)
                        || existing.to_str().is_none()
                    {
                        return Err(invalid_sprite_path());
                    }
                    resolved = existing.into_path_buf();
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => (),
                Err(e) => return Err(e.into()),
            }
        }
        if resolved == root.as_path() {
            return Err(invalid_sprite_path());
        }
        Ok(resolved)
    };
    let source = resolve(source)?;
    let output = match output {
        Some(path) => Some(resolve(path)?),
        None if slice => {
            let stem = source
                .file_stem()
                .and_then(|s| s.to_str())
                .ok_or_else(invalid_sprite_path)?;
            Some(resolve(
                &source.with_file_name(format!("{stem}.flipbook.ron")),
            )?)
        }
        None => None,
    };
    if !slice {
        if stop() {
            return Err(SpriteToolError::Io(io::ErrorKind::Interrupted.into()));
        }
        // The packer recursively enumerates the source. Check junctions before descent.
        let mut dirs = vec![source.clone()];
        while let Some(dir) = dirs.pop() {
            if stop() {
                return Err(SpriteToolError::Io(io::ErrorKind::Interrupted.into()));
            }
            for entry in fs::read_dir(dir)? {
                let entry = entry?;
                let path = entry.path();
                if is_link_at(&path)? {
                    return Err(invalid_sprite_path());
                }
                if entry.file_type()?.is_dir() {
                    dirs.push(path);
                }
            }
        }
    }
    Ok((source, output))
}

#[cfg(feature = "delivery")]
pub fn run_sprite_action(project: &Path, action: &str, options: SpriteOptions) -> Outcome {
    sprite_controlled(project, action, options, &|| false)
}
#[cfg(feature = "delivery")]
pub(super) fn sprite_controlled(
    project: &Path,
    action: &str,
    options: SpriteOptions,
    stop: &dyn Fn() -> bool,
) -> Outcome {
    use nara_cook::sprite_tools::{
        SpriteAtlasRequest, SpriteSliceMode, SpriteSliceRequest, sprite_atlas,
        sprite_slice_interruptible,
    };
    if stop() {
        let error = SpriteToolError::Io(io::ErrorKind::Interrupted.into());
        let code = if action == "sprite-slice" {
            "nara.asset.sprite_slice"
        } else {
            "nara.asset.sprite_atlas"
        };
        return Ok(Report::error(
            sprite_failure(&error),
            code,
            error.to_string(),
        ));
    }
    if options.paths.len() != 1 {
        return Ok(Report::error(
            FailureKind::Usage,
            "nara.cli.invalid_arguments",
            format!("expected a single source path for {action}"),
        ));
    }
    let (source, output) = match sprite_paths(
        project,
        &options.paths[0],
        options.output.as_deref(),
        action == "sprite-slice",
        stop,
    ) {
        Ok(paths) => paths,
        Err(e) => {
            return Ok(Report::error(
                sprite_failure(&e),
                "nara.asset.sprite_path",
                e.to_string(),
            ));
        }
    };
    if action == "sprite-slice" {
        let grid = options.cols.is_some() || options.rows.is_some();
        let cell = options.cell_width.is_some() || options.cell_height.is_some();
        let modes = usize::from(grid) + usize::from(cell) + usize::from(options.alpha_islands);
        let mode = match (modes, grid, cell, options.alpha_islands) {
            (1, true, false, false) => match (options.cols, options.rows) {
                (Some(cols), Some(rows)) => SpriteSliceMode::Grid { cols, rows },
                _ => {
                    return Ok(Report::error(
                        FailureKind::Usage,
                        "nara.cli.invalid_arguments",
                        "sprite-slice requires both --cols and --rows",
                    ));
                }
            },
            (1, false, true, false) => match (options.cell_width, options.cell_height) {
                (Some(width), Some(height)) => SpriteSliceMode::CellSize { width, height },
                _ => {
                    return Ok(Report::error(
                        FailureKind::Usage,
                        "nara.cli.invalid_arguments",
                        "sprite-slice requires both --cell-width and --cell-height",
                    ));
                }
            },
            (1, false, false, true) => SpriteSliceMode::AlphaIslands {
                alpha_threshold: 0,
                min_pixels: 1,
            },
            _ => {
                return Ok(Report::error(
                    FailureKind::Usage,
                    "nara.cli.invalid_arguments",
                    "choose one slicing mode: --cols/--rows, --cell-width/--cell-height, or --alpha-islands",
                ));
            }
        };
        let output = output.ok_or("missing slice output")?;
        let request = SpriteSliceRequest {
            source,
            output,
            mode,
            dry_run: options.dry_run,
            overwrite: options.overwrite,
        };
        return match sprite_slice_interruptible(&request, stop) {
            Ok(report) => Ok(Report::new(json!({
                "project": project,
                "action": action,
                "source": request.source,
                "output": request.output,
                "dry_run": request.dry_run,
                "applied": !request.dry_run,
                "report": report,
            }))
            .executed(Execution::known(!request.dry_run))),
            Err(error) => {
                let kind = sprite_failure(&error);
                Ok(Report::error(
                    kind,
                    "nara.asset.sprite_slice",
                    error.to_string(),
                ))
            }
        };
    }

    let source_dir = source;
    let (output_dir, stem) = match output {
        Some(resolved) => {
            let is_file_hint = resolved
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| {
                    ext.eq_ignore_ascii_case("json") || ext.eq_ignore_ascii_case("png")
                });
            if is_file_hint {
                let stem = resolved
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("atlas")
                    .to_owned();
                let dir = resolved
                    .parent()
                    .filter(|p| !p.as_os_str().is_empty())
                    .unwrap_or(project)
                    .to_path_buf();
                (dir, stem)
            } else {
                (resolved, "atlas".to_owned())
            }
        }
        None => (source_dir.clone(), "atlas".to_owned()),
    };
    let mut request = SpriteAtlasRequest {
        source_dir,
        output_dir,
        stem,
        allow_rotation: options.allow_rotation,
        dry_run: options.dry_run,
        overwrite: options.overwrite,
        ..SpriteAtlasRequest::default()
    };
    if let Some(padding) = options.padding {
        request.padding = padding;
    }
    if let Some(extrude) = options.extrude {
        request.extrude = extrude;
    }
    if let Some(max_size) = options.max_size {
        request.max_page_size = max_size;
    }
    let result = if stop() {
        Err(SpriteToolError::Io(io::ErrorKind::Interrupted.into()))
    } else {
        sprite_atlas(&request)
    };
    match result {
        Ok(report) => {
            let diagnostics = report
                .hygiene
                .iter()
                .map(|issue| {
                    let severity = match issue.severity.as_str() {
                        "error" => DiagnosticSeverity::Error,
                        "info" => DiagnosticSeverity::Info,
                        _ => DiagnosticSeverity::Warning,
                    };
                    Diagnostic::new(issue.code.clone(), severity, "asset", issue.message.clone())
                        .at_path(issue.sprite_or_page.clone())
                })
                .collect();
            Ok(Report::new(json!({
                "project": project,
                "action": action,
                "source_dir": request.source_dir,
                "output_dir": request.output_dir,
                "stem": request.stem,
                "dry_run": request.dry_run,
                "applied": !request.dry_run,
                "report": report,
            }))
            .executed(Execution::known(!request.dry_run))
            .with(diagnostics))
        }
        Err(SpriteToolError::Oversized(issue)) => Ok(Report::new(json!({
            "project": project,
            "action": action,
            "applied": false,
        }))
        .with(vec![
            Diagnostic::error(&issue.code, "asset", issue.message).at_path(issue.sprite_or_page),
        ])
        .failed(FailureKind::Domain)),
        Err(error) => {
            let kind = sprite_failure(&error);
            Ok(Report::error(
                kind,
                "nara.asset.sprite_atlas",
                error.to_string(),
            ))
        }
    }
}

#[cfg(not(feature = "delivery"))]
pub fn run_sprite_action(_project: &Path, action: &str, _options: SpriteOptions) -> Outcome {
    Ok(Report::error(
        FailureKind::Tool,
        "nara.cli.unavailable",
        format!("{action} requires the delivery feature"),
    ))
}

pub fn codegen(project: &Path, check: bool, editor_ipc: Option<&Path>, _trusted: bool) -> Outcome {
    use crate::workflow::codegen::{CodegenError, CodegenOptions, run_codegen};
    use nara_cook::asset_ops::TxError;
    let options = CodegenOptions {
        check,
        editor_ipc_dir: editor_ipc.map(Path::to_path_buf),
    };
    match run_codegen(project, &options) {
        Ok(report) => {
            let mut diagnostics = Vec::new();
            let mut out = Report::new(json!({
                "project": report.project,
                "check": report.check,
                "editor_ipc": editor_ipc,
                "in_sync": report.in_sync,
                "applied": !check && report.written_files > 0,
                "transaction_id": report.transaction_id,
                "written_files": report.written_files,
                "unchanged_files": report.unchanged_files,
                "coalesced_rebuild_triggers": report.coalesced_rebuild_triggers,
                "provenance": report.provenance,
                "files": report.files,
            }));
            if check && !report.in_sync {
                diagnostics.push(Diagnostic::error(
                    "nara.codegen.out_of_date",
                    "codegen",
                    "Generated sources are out of date; run `nara codegen` to update them.",
                ));
                out = out.with(diagnostics).failed(FailureKind::Domain);
            }
            Ok(out.executed(Execution::transaction(
                report.written_files > 0,
                report.transaction_id,
            )))
        }
        Err(CodegenError::EditorConflict(conflicts)) => {
            let diagnostics = conflicts
                .iter()
                .map(|c| {
                    Diagnostic::error("nara.editor.write_lease_conflict", "codegen", &c.detail)
                        .at_path(c.path.clone())
                })
                .collect();
            Ok(Report::new(json!({
                "project": project,
                "check": check,
                "editor_ipc": editor_ipc,
                "in_sync": false,
                "conflicts": conflicts,
            }))
            .with(diagnostics)
            .failed(FailureKind::Domain))
        }
        Err(error) => {
            if let CodegenError::Transaction(tx) = &error
                && let Some(report) = transaction_failure(
                    json!({"project":project,"check":check,"in_sync":false}),
                    tx,
                    None,
                )
            {
                return Ok(report);
            }
            let kind = match &error {
                CodegenError::Project(nara_cook::project::ProjectCheckError::Read { .. }) => {
                    FailureKind::Tool
                }
                CodegenError::Project(_) | CodegenError::Inventory(_) => FailureKind::Domain,
                CodegenError::Transaction(
                    TxError::Conflict(_) | TxError::InvalidPath { .. } | TxError::Hook(_),
                ) => FailureKind::Domain,
                CodegenError::Io(_)
                | CodegenError::Json(_)
                | CodegenError::Editor(_)
                | CodegenError::InvalidLease
                | CodegenError::Transaction(_) => FailureKind::Tool,
                CodegenError::EditorConflict(_) => FailureKind::Domain,
            };
            Ok(Report::new(json!({
                "project": project,
                "check": check,
                "editor_ipc": editor_ipc,
                "in_sync": false,
            }))
            .with(vec![Diagnostic::error(
                "nara.codegen.failed",
                "codegen",
                error.to_string(),
            )])
            .failed(kind))
        }
    }
}

fn normalize_asset_rel_path(project: &Path, raw: &Path) -> Result<String, String> {
    if raw.to_str().is_none() {
        return Err("asset path must be valid UTF-8".into());
    }
    let rel = if raw.is_absolute() {
        let root = CanonicalPath::resolve_existing(project).map_err(|e| e.to_string())?;
        let external = root.for_external_tool();
        raw.strip_prefix(project)
            .or_else(|_| raw.strip_prefix(root.as_path()))
            .or_else(|_| raw.strip_prefix(external.as_ref()))
            .map_err(|_| format!("asset path '{}' escapes project root", raw.display()))?
    } else {
        raw
    };
    let mut parts = Vec::new();
    for component in rel.components() {
        match component {
            Component::CurDir => continue,
            Component::Normal(part) => {
                let text = part
                    .to_str()
                    .ok_or_else(|| "asset path must be valid UTF-8".to_owned())?;
                parts.push(text);
            }
            _ => return Err(format!("invalid asset path '{}'", raw.display())),
        }
    }
    if parts.is_empty() {
        return Err(format!("invalid asset path '{}'", raw.display()));
    }
    Ok(parts.join("/"))
}

fn has_sidecar(project: &Path, normalized: &str) -> std::io::Result<bool> {
    use nara_core::fs::{SafeDir, journal::optional_not_found};
    let mut dir = SafeDir::open_canonical_root(project)?;
    let mut parts = normalized.split('/');
    let name = parts.next_back().ok_or(std::io::ErrorKind::InvalidInput)?;
    for part in parts {
        dir = dir.open_dir(part)?;
    }
    Ok(optional_not_found(dir.file_entry(&format!("{name}.meta")))?.is_some())
}

#[cfg(all(test, unix))]
#[test]
fn sidecar_probe_rejects_linked_files_and_directories() {
    use std::os::unix::fs::symlink;
    let root = tempfile::tempdir().unwrap();
    let other = tempfile::tempdir().unwrap();
    let target = other.path().join("model.glb.meta");
    std::fs::write(&target, b"meta").unwrap();
    assert!(!has_sidecar(root.path(), "model.glb").unwrap());
    symlink(&target, root.path().join("model.glb.meta")).unwrap();
    symlink(other.path(), root.path().join("linked")).unwrap();
    assert!(has_sidecar(root.path(), "model.glb").is_err());
    assert!(has_sidecar(root.path(), "linked/model.glb").is_err());
}

#[cfg(all(test, feature = "delivery"))]
#[test]
fn cancelled_atlas_stops_before_packing() {
    let root = tempfile::tempdir().unwrap();
    fs::create_dir(root.path().join("sprites")).unwrap();
    let options = SpriteOptions {
        paths: vec!["sprites".into()],
        ..Default::default()
    };
    let report = sprite_controlled(root.path(), "sprite-atlas", options, &|| true).unwrap();
    let interrupted = SpriteToolError::Io(io::ErrorKind::Interrupted.into());
    assert_eq!(report.diagnostics[0].message, interrupted.to_string());
    assert_eq!(report.failure, Some(sprite_failure(&interrupted)));
}

pub fn transaction(project: &Path, action: &str, options: TransactionOptions) -> Outcome {
    transaction_controlled(project, action, options, &|| false)
}
pub(super) fn transaction_controlled(
    project: &Path,
    action: &str,
    options: TransactionOptions,
    stop: &dyn Fn() -> bool,
) -> Outcome {
    use crate::workflow::codegen::{AuthoringLease, AuthoringLeaseError};
    use nara_cook::asset_ops::{
        AssetCpRequest, AssetMvRequest, AssetOpError, TxError, asset_apply_settings_with_hooks,
        asset_cp_with_hooks, asset_mv_with_hooks, recover_pending_transactions_with_hook,
    };
    use std::cell::RefCell;

    let expected_paths = match action {
        "mv" | "cp" => 2,
        "apply" => 1,
        "recover" => 0,
        _ => {
            return Ok(Report::error(
                FailureKind::Usage,
                "nara.asset.invalid_action",
                "unknown asset operation",
            ));
        }
    };
    if options.paths.len() != expected_paths {
        return Ok(Report::error(
            FailureKind::Usage,
            "nara.asset.invalid_path",
            format!("{action} requires {expected_paths} paths"),
        ));
    }
    let base_meta = || {
        let mut data = serde_json::to_value(&options).unwrap_or_else(|_| json!({}));
        data["project"] = json!(project);
        data["action"] = action.into();
        data["applied"] = false.into();
        data
    };

    if let Some(ipc) = options.editor_ipc.as_deref()
        && !ipc.is_absolute()
    {
        return Ok(Report::new(base_meta())
            .with(vec![Diagnostic::error(
                "nara.editor.lease_failed",
                "asset",
                "Expected an absolute --editor-ipc-dir directory",
            )])
            .failed(FailureKind::Tool));
    }

    let lease_slot: RefCell<Option<AuthoringLease>> = RefCell::new(None);
    let lease_error: RefCell<Option<AuthoringLeaseError>> = RefCell::new(None);
    let running = || {
        if stop() {
            Err(TxError::Hook("Operation cancelled".into()))
        } else {
            Ok(())
        }
    };
    let mut acquire_hook = |paths: &[String]| -> Result<(), TxError> {
        running()?;
        match AuthoringLease::acquire(project, options.editor_ipc.as_deref(), "asset-op", paths) {
            Ok(lease) => {
                *lease_slot.borrow_mut() = lease;
                running()
            }
            Err(err) => {
                let message = err.to_string();
                *lease_error.borrow_mut() = Some(err);
                Err(TxError::Hook(message))
            }
        }
    };
    let mut before_publish_hook = || -> Result<(), TxError> {
        if let Some(lease) = lease_slot.borrow().as_ref()
            && let Err(err) = lease.check()
        {
            let message = err.to_string();
            *lease_error.borrow_mut() = Some(err);
            return Err(TxError::Hook(message));
        }
        running()
    };

    if action == "recover" {
        let recovered = recover_pending_transactions_with_hook(project, &mut acquire_hook);
        lease_slot.borrow_mut().take();
        let lease = lease_error.into_inner();
        return match recovered {
            Ok(report) => {
                let mut data = serde_json::to_value(&report)?;
                data["project"] = json!(project);
                data["action"] = "recover".into();
                data["applied"] = (report.recovered > 0 || report.cleaned_orphans > 0).into();
                Ok(Report::new(data).executed(Execution::known(
                    report.recovered > 0 || report.cleaned_orphans > 0,
                )))
            }
            Err(error) => {
                // Recovery processes journals in sequence. An error carries no completed count.
                let mut data = base_meta();
                data["applied"] = serde_json::Value::Null;
                data["needs_recovery"] = true.into();
                if let Some(err) = lease {
                    data["lease_error"] = err.to_string().into();
                }
                let (kind, code) = match &error {
                    TxError::Conflict(_) => (FailureKind::Domain, "nara.asset.conflict"),
                    _ => (FailureKind::Tool, "nara.asset.recovery_failed"),
                };
                Ok(Report::new(data)
                    .executed(Execution::unknown().recovery())
                    .with(vec![Diagnostic::error(code, "asset", error.to_string())])
                    .failed(kind))
            }
        };
    }

    let mut norm_paths = Vec::with_capacity(options.paths.len());
    for p in &options.paths {
        match normalize_asset_rel_path(project, p) {
            Ok(s) => norm_paths.push(s),
            Err(message) => {
                return Ok(Report::new(base_meta())
                    .with(vec![Diagnostic::error(
                        "nara.asset.invalid_path",
                        "asset",
                        message,
                    )])
                    .failed(FailureKind::Usage));
            }
        }
    }

    if action == "apply" && options.settings.is_none() && options.target_height.is_none() {
        return Ok(Report::new(base_meta())
            .with(vec![Diagnostic::error(
                "nara.cli.invalid_arguments",
                "asset",
                "asset apply requires --settings <ron-or-path> or --target-height <meters>",
            )])
            .failed(FailureKind::Usage));
    }

    let mut plan_value = None;
    let mut plan_diagnostics = Vec::new();
    if action == "apply"
        && let Some(target_height) = options.target_height
    {
        let probed = probe_controlled(
            project,
            &norm_paths[0],
            None,
            true,
            Some(target_height),
            stop,
        )?;
        if let Some(kind) = probed.failure {
            let mut data = base_meta();
            data["probe"] = probed.data;
            return Ok(Report::new(data).with(probed.diagnostics).failed(kind));
        }
        let placement = &probed.data["plan"]["placement"];
        if placement.is_null() {
            return Ok(Report::new(base_meta())
                .with(vec![Diagnostic::error(
                    "nara.asset.invalid_target_height",
                    "asset",
                    "--target-height requires a model with valid nonzero bounds",
                )])
                .failed(FailureKind::Domain));
        }
        if options.settings.is_none() && has_sidecar(project, &norm_paths[0])? {
            let mut data = base_meta();
            data["sidecar_changed"] = false.into();
            data["placement_advisory"] = placement.clone();
            return Ok(Report::new(data)
                .executed(Execution::known(false))
                .with(probed.diagnostics));
        }
        plan_value = probed.data.get("plan").cloned();
        plan_diagnostics = probed.diagnostics;
    }

    let result = match action {
        "mv" => asset_mv_with_hooks(
            project,
            &AssetMvRequest {
                src: norm_paths[0].clone(),
                dst: norm_paths[1].clone(),
                overwrite: options.overwrite,
                dry_run: options.dry_run,
            },
            &mut acquire_hook,
            &mut before_publish_hook,
        ),
        "cp" => asset_cp_with_hooks(
            project,
            &AssetCpRequest {
                src: norm_paths[0].clone(),
                dst: norm_paths[1].clone(),
                overwrite: options.overwrite,
                dry_run: options.dry_run,
            },
            &mut acquire_hook,
            &mut before_publish_hook,
        ),
        "apply" => asset_apply_settings_with_hooks(
            project,
            &norm_paths[0],
            options.settings.as_deref(),
            options.dry_run,
            options.overwrite,
            &mut acquire_hook,
            &mut before_publish_hook,
        ),
        _ => unreachable!(),
    };
    lease_slot.borrow_mut().take();

    let lease = lease_error.into_inner();
    if let Err(AssetOpError::Transaction(error)) = &result
        && let Some(report) =
            transaction_failure(base_meta(), error, lease.as_ref().map(ToString::to_string))
    {
        return Ok(report);
    }
    if let Some(err) = lease {
        return match err {
            AuthoringLeaseError::Conflict(conflicts) => {
                let mut data = base_meta();
                data["conflicts"] = json!(conflicts);
                let diagnostics = conflicts
                    .iter()
                    .map(|c| {
                        Diagnostic::error("nara.editor.write_lease_conflict", "asset", &c.detail)
                            .at_path(c.path.clone())
                    })
                    .collect();
                Ok(Report::new(data)
                    .with(diagnostics)
                    .failed(FailureKind::Domain))
            }
            other => Ok(Report::new(base_meta())
                .with(vec![Diagnostic::error(
                    "nara.editor.lease_failed",
                    "asset",
                    other.to_string(),
                )])
                .failed(FailureKind::Tool)),
        };
    }

    match result {
        Ok(report) => {
            let mut data = serde_json::to_value(&report)?;
            data["project"] = json!(project);
            data["action"] = action.into();
            data["overwrite"] = options.overwrite.into();
            data["editor_ipc"] = json!(options.editor_ipc);
            if let Some(settings) = &options.settings {
                data["settings"] = json!(settings);
            }
            if let Some(target_height) = options.target_height {
                data["target_height"] = json!(target_height);
            }
            if let Some(plan) = plan_value {
                if let Some(placement) = plan.get("placement") {
                    data["placement"] = placement.clone();
                }
                data["plan"] = plan;
            }
            let mut diagnostics = report.diagnostics;
            diagnostics.extend(plan_diagnostics);
            Ok(Report::new(data)
                .executed(Execution::transaction(
                    report.applied,
                    report.transaction_id,
                ))
                .with(diagnostics))
        }
        Err(error) => {
            let data = base_meta();
            let (kind, code) = match &error {
                AssetOpError::InvalidPath { .. }
                | AssetOpError::Transaction(TxError::InvalidPath { .. }) => {
                    (FailureKind::Usage, "nara.asset.invalid_path")
                }
                AssetOpError::InvalidMeta(_) => (FailureKind::Domain, "nara.asset.invalid_meta"),
                AssetOpError::Conflict(_) | AssetOpError::Transaction(TxError::Conflict(_)) => {
                    (FailureKind::Domain, "nara.asset.conflict")
                }
                AssetOpError::Transaction(_) | AssetOpError::Io(_) => {
                    (FailureKind::Tool, "nara.asset.transaction_failed")
                }
            };
            let message = error.to_string();
            Ok(Report::new(data)
                .with(vec![Diagnostic::error(code, "asset", message)])
                .failed(kind))
        }
    }
}

#[cfg(feature = "delivery")]
pub fn shader_check(project: &Path, target: &str, mut stop: impl FnMut() -> bool) -> Report {
    use nara_cook::source::{Inspection, InspectionMode, inspection_catalog};
    let index = match Inspection::open_metadata_only(project) {
        Ok(index) => index,
        Err(error) => return Report::new(json!({})).with(error.diagnostics().to_vec()),
    };
    let asset = match index.resolve(target) {
        Ok(asset) => asset,
        Err(error) => return Report::new(json!({})).with(error.diagnostics().to_vec()),
    };
    if !nara_cook::check::is_shader_importer(asset.meta().importer()) {
        return if asset.meta().importer() == nara_asset_core::classification::SHADER_LIB_IMPORTER {
            Report::error(
                FailureKind::Domain,
                "nara.shader.library",
                "Check a shader entry point that imports this library.",
            )
        } else {
            Report::error(
                FailureKind::Usage,
                "nara.shader.invalid",
                "The target is not a shader entry point",
            )
        };
    }
    let mut diagnostics = Vec::new();
    let catalog = match inspection_catalog(project, &mut diagnostics) {
        Ok(catalog) => catalog,
        Err(error) => return Report::new(json!({})).with(error.diagnostics().to_vec()),
    };
    match index.inspect_dependencies(
        None,
        &[asset],
        Some(&catalog),
        InspectionMode::Validate,
        &mut stop,
    ) {
        Ok(report) => diagnostics.extend(report.diagnostics),
        Err(error) => diagnostics
            .extend_from_slice(crate::workflow::inspect::InspectError::from(error).diagnostics()),
    }
    Report::new(json!({"asset_id":asset.id(), "path":asset.path()})).with(diagnostics)
}

#[cfg(not(feature = "delivery"))]
pub(super) fn sprite_controlled(
    project: &Path,
    action: &str,
    options: SpriteOptions,
    _stop: &dyn Fn() -> bool,
) -> Outcome {
    run_sprite_action(project, action, options)
}
