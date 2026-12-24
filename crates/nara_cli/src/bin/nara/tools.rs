use super::*;
use probe::{
    PROBE_PROTOCOL_VERSION, PROBE_WORKER_SUBCOMMAND, ProbeLimits, ProbeRequest, ProbeStatus,
};

pub(super) fn probe_asset(project: &Path, path: &str, ram: Option<u64>, plan: bool) -> Outcome {
    let mut limits = ProbeLimits::default();
    if let Some(bytes) = ram {
        limits.max_worker_ram_bytes = bytes;
    }
    let request = ProbeRequest {
        protocol_version: PROBE_PROTOCOL_VERSION,
        path: path.into(),
        project_root: Some(
            std::path::absolute(project)?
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
        data["plan"] =
            json!({"status":"preview","applied":false,"detected_kind":probe.detected_kind});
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

// CLI-owned explanations supplement the engine catalog when a code is local to the frontend.
const LOCAL: &[(&str, &str, &str)] = &[
    (
        "nara.cli.invalid_arguments",
        "Invalid command or argument",
        "Check the subcommand and its options with nara --help.",
    ),
    (
        "nara.cli.trust_required",
        "Project execution requires trust",
        "Review the project before supplying --trusted.",
    ),
    (
        "nara.assets.missing_sidecar",
        "Missing asset metadata",
        "Preview missing sidecars with nara check --fix --dry-run, then use nara check --fix.",
    ),
    (
        "nara.probe.resource_limit",
        "Asset inspection exceeded a resource limit",
        "Inspect limit_breach and reduce the asset size or complexity before probing again.",
    ),
    (
        "nara.capture.no_server",
        "Live capture unavailable",
        "Attach a live capture server or request an offline preview with nara capture --offline.",
    ),
    (
        "nara.session.disconnected",
        "No live supervisor",
        "Start the game with nara session start --trusted in a separate terminal.",
    ),
];
pub(super) fn explain(code: &str) -> Outcome {
    if let Some(entry) = catalog::explain_code(code) {
        let text = format!(
            "{}: {}\n{}\n{}\n{}\n{}",
            entry.code, entry.title, entry.cause, entry.fix, entry.example, entry.doc_ref
        );
        return Ok(Report::new(json!(entry)).text(text));
    }
    if let Some((_, title, fix)) = LOCAL.iter().find(|e| e.0 == code) {
        return Ok(Report::new(json!({"code":code,"title":title,"fix":fix}))
            .text(format!("{code}: {title}\n{fix}")));
    }
    let mut candidates: Vec<_> = catalog::all_explain_codes()
        .into_iter()
        .map(|e| e.code)
        .chain(LOCAL.iter().map(|e| e.0.into()))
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
