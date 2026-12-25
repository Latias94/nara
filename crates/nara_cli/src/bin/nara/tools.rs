use super::*;
use probe::{
    PROBE_PROTOCOL_VERSION, PROBE_WORKER_SUBCOMMAND, ProbeLimits, ProbeRequest, ProbeStatus,
};

pub(super) fn probe_asset(
    project: &Path,
    path: &str,
    ram: Option<u64>,
    plan: bool,
    target_height: Option<f32>,
) -> Outcome {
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
    let probe = probe::run_isolated_probe(
        &env::current_exe()?,
        &[PROBE_WORKER_SUBCOMMAND.into()],
        &request,
        || false,
    );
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

use nara_cook::sprite_tools::SpriteToolError;
use nara_core::fs::{CanonicalPath, is_link_at};
use std::path::{Component, PathBuf};

fn sprite_failure(error: &SpriteToolError) -> FailureKind {
    match error {
        SpriteToolError::InvalidRequest(_) => FailureKind::Usage,
        SpriteToolError::Io(e) if e.kind() != io::ErrorKind::AlreadyExists => FailureKind::Tool,
        _ => FailureKind::Domain,
    }
}

fn invalid_sprite_path() -> SpriteToolError {
    SpriteToolError::InvalidRequest(
        "expected UTF-8 paths inside the project without links or traversal".into(),
    )
}

fn sprite_paths(
    project: &Path,
    source: &Path,
    output: Option<&Path>,
    slice: bool,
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
        // The packer recursively enumerates the source. Check junctions before descent.
        let mut dirs = vec![source.clone()];
        while let Some(dir) = dirs.pop() {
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

pub(super) fn run_sprite_action(
    project: &Path,
    action: &str,
    options: args::SpriteOptions,
) -> Outcome {
    use nara_cook::sprite_tools::{
        SpriteAtlasRequest, SpriteSliceMode, SpriteSliceRequest, sprite_atlas, sprite_slice,
    };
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
        return match sprite_slice(&request) {
            Ok(report) => Ok(Report::new(json!({
                "project": project,
                "action": action,
                "source": request.source,
                "output": request.output,
                "dry_run": request.dry_run,
                "applied": !request.dry_run,
                "report": report,
            }))),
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
    match sprite_atlas(&request) {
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

pub(super) fn explain(code: &str) -> Outcome {
    if let Some(entry) = catalog::explain_code(code) {
        let text = format!(
            "{}: {}\n{}\n{}\n{}\n{}",
            entry.code, entry.title, entry.cause, entry.fix, entry.example, entry.doc_ref
        );
        return Ok(Report::new(json!(entry)).text(text));
    }
    let mut candidates: Vec<_> = catalog::all_explain_codes()
        .into_iter()
        .map(|e| e.code)
        .collect();
    candidates.sort();
    candidates.dedup();
    candidates.sort_by_cached_key(|s| args::distance(code, s));
    candidates.truncate(3);
    let mut r = Report::error(
        FailureKind::Usage,
        "nara.cli.invalid_arguments",
        format!(
            "unknown diagnostic '{code}' — did you mean '{}'?",
            candidates.join("', '")
        ),
    );
    r.data["suggestions"] = json!(candidates);
    Ok(r)
}
pub(super) fn scaffold(role: &str) -> Outcome {
    let source = match role {
        "2d" => {
            "fn material_fragment(sampled: vec4f, tint: vec4f, uv: vec2f) -> vec4f {\n    return sampled * tint;\n}"
        }
        "3d" => {
            "fn surface_override(input: SurfaceOverrideInput) -> SurfaceOverrideOutput {\n    return SurfaceOverrideOutput(input.base_color, input.world_normal, input.metallic,\n        0.5, input.ao, input.emissive, input.alpha_cutoff);\n}"
        }
        "post" => {
            "@group(0) @binding(0) var scene: texture_2d<f32>;\n@group(0) @binding(1) var linear_sampler: sampler;\n@fragment fn fs_main(@builtin(position) p: vec4f) -> @location(0) vec4f {\n    return textureSampleLevel(scene, linear_sampler, p.xy / vec2f(textureDimensions(scene)), 0.0);\n}"
        }
        "ui" => {
            "@vertex fn vs_main(@builtin(vertex_index) v: u32, @builtin(instance_index) i: u32) -> FretVertex {\n    return fret_quad_vertex(v, i, 0.0);\n}\n@fragment fn fs_main(input: FretVertex) -> @location(0) vec4f {\n    let item = fret_instances[input.instance];\n    return fret_target_color(vec4f(1.0) * fret_clip_coverage(input, item.clip));\n}"
        }
        _ => unreachable!(),
    };
    Ok(Report::new(json!({"role":role,"source":source})).text(source))
}

pub(super) fn codegen(
    project: &Path,
    check: bool,
    editor_ipc: Option<&Path>,
    _trusted: bool,
) -> Outcome {
    use nara_project::workflow::codegen::{CodegenError, CodegenOptions, run_codegen};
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
            Ok(out)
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
            let kind = match &error {
                CodegenError::Project(_) | CodegenError::Inventory(_) => FailureKind::Domain,
                CodegenError::Io(_)
                | CodegenError::Json(_)
                | CodegenError::Editor(_)
                | CodegenError::InvalidLease => FailureKind::Tool,
                CodegenError::EditorConflict(_) => FailureKind::Domain,
            };
            Ok(Report::error(kind, "nara.codegen.failed", error.to_string()))
        }
    }
}
pub(super) fn transaction(
    project: &Path,
    action: &str,
    options: args::TransactionOptions,
) -> Outcome {
    let mut data = serde_json::to_value(options)?;
    data["project"] = json!(project);
    data["action"] = action.into();
    data["applied"] = false.into();
    data["status"] = "unavailable".into();
    Ok(Report::new(data)
        .with(vec![Diagnostic::error(
            "nara.asset.transaction_unavailable",
            "asset",
            "Authoring transactions are unavailable. No files changed.",
        )])
        .failed(FailureKind::Tool))
}
