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

pub(super) fn run_sprite_action(
    project: &Path,
    action: &str,
    options: args::SpriteOptions,
) -> Outcome {
    let data = json!({
        "project": project, "action": action, "options": options,
        "applied": false, "status": "unavailable",
    });
    Ok(Report::new(data)
        .with(vec![Diagnostic::error(
            "nara.asset.sprite_unavailable",
            "asset",
            "sprite tools integration pending Track 2 merge",
        )])
        .failed(FailureKind::Tool))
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
