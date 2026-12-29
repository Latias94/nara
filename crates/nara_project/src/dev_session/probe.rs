//! Isolated untrusted asset probe worker & parent supervisor (ADR-011 §4).
//!
//! Performs layered header-first inspection of `.glb`/`.gltf`, `.flipbook.ron`, `.aseprite.json`,
//! `.animgraph.ron`, `.anim.ron`, `.timeline.ron`, images (`.png`/`.ktx2`/`.jpg`/`.webp`/`.hdr`/`.exr`),
//! and audio (`.wav`/`.ogg`/`.opus`) inside a short-lived read-only worker subprocess bounded by OS
//! Job Object / `setrlimit` caps (`512 MiB` RAM, `3s` CPU, `5s` wallclock, `64 MiB` main file,
//! `128 MiB` closure, `1 MiB` report).

use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    ffi::OsString,
    fs::{self, File},
    io::{self, Read, Write},
    path::{Component, Path, PathBuf},
    time::Duration,
};

use nara_asset_core::{SuffixClassification, classify_authoring_filename};
use nara_cook::process::{IsolatedBreach, IsolatedRun, ProcessLimits, exchange_isolated};
use nara_core::{fs::CanonicalPath, vfs::join_native_path};
pub use nara_dev_protocol::probe::{
    PROBE_PROTOCOL_VERSION, ProbeAnimationFacts, ProbeAudioFacts, ProbeClipFacts, ProbeDiagnostic,
    ProbeImageFacts, ProbeJointNode, ProbeLimitBreach, ProbeLimitKind, ProbeLimits,
    ProbeModelFacts, ProbePlacementPlan, ProbeReport, ProbeRequest, ProbeSkeletonFacts,
    ProbeSpriteAnimFacts, ProbeStatus,
};
use serde_json::{Value, json};
mod gltf;

/// Project a read-only plan from the bounded report without reopening any files.
pub fn build_asset_plan(probe: &ProbeReport, target_height: Option<f32>) -> Value {
    let mut warnings = Vec::new();
    let mut actions = vec!["Review import settings before cooking."];
    let mut settings = json!({"importer": probe.detected_kind});
    let mut placement = None;
    if let Some(model) = &probe.model {
        let height = target_height.or_else(|| gltf::default_height(model));
        settings = json!({
            "importer": probe.detected_kind,
            "import_skins": model.skin_count > 0,
            "import_animations": !model.clips.is_empty(),
            "scale_policy": if height.is_some() { "FitHeight" } else { "Preserve" },
            "target_height": height,
            "ground_policy": "AlignMinYToZero",
        });
        if probe.status == ProbeStatus::Ok {
            placement = model.rest_bounds.and_then(|b| gltf::placement(b, height));
        }
        if placement.is_none() {
            warnings.push("No valid placement for the requested height and rest bounds".into());
        }
        for (n, issue, action) in [
            (
                model.missing_base_color_textures,
                "primitives without base color textures",
                "Check whether solid material colors are intentional.",
            ),
            (
                model.missing_texcoord_primitives,
                "primitives missing texture coordinates",
                "Unwrap the missing UV sets.",
            ),
            (
                model.degenerate_uv_triangles,
                "degenerate UV triangles",
                "Repair collapsed UV triangles before baking.",
            ),
            (
                model.duplicate_geometry_groups,
                "duplicate geometry groups",
                "Reuse shared geometry for repeated primitives.",
            ),
            (
                model.unchecked_primitives,
                "primitives with incomplete buffer inspection",
                "Check referenced buffers and accessor formats.",
            ),
        ] {
            if n > 0 {
                warnings.push(format!("{n} {issue}"));
                actions.push(action);
            }
        }
        for rig in &model.skeletons {
            if rig.rig_convention.is_some() && !rig.missing_core_humanoid_bones.is_empty() {
                warnings.push(format!(
                    "Missing humanoid bones: {}",
                    rig.missing_core_humanoid_bones.join(", ")
                ));
            }
        }
    } else if let Some(image) = &probe.image {
        settings["dimensions"] = json!([image.width, image.height]);
        actions.push("Review color space and sprite slicing.");
    }
    warnings.extend(probe.diagnostics.iter().map(|d| d.message.clone()));
    if probe.status != ProbeStatus::Ok {
        actions = vec!["Resolve probe diagnostics and repeat the probe."];
    }
    json!({
        "status": "plan",
        "applied": false,
        "detected_kind": probe.detected_kind,
        "placement": placement,
        "recommended_import_settings": settings,
        "hygiene_warnings": warnings,
        "next_actions": actions,
    })
}

const MAX_SKIN_JOINTS_RUNTIME: usize = 256;
const MAX_REQUEST_BYTES: usize = 256 * 1024;
const MAX_STDERR_BYTES: usize = 64 * 1024;

/// Hidden internal subcommand accepted by the `nara` CLI binary to act as the isolated probe worker.
pub const PROBE_WORKER_SUBCOMMAND: &str = "__probe-worker";

fn normalize_joined_path(base: &Path, rel: impl AsRef<Path>) -> PathBuf {
    let joined = join_native_path(base, rel);
    CanonicalPath::resolve(&joined).map_or(joined, CanonicalPath::into_path_buf)
}

/// Resolves a user-supplied asset probe target consistently across CLI and MCP:
/// checks `<project>/<path>` first, then falls back to `<project>/<assets_dir>/<path>`
/// for relative paths when not already found at the project root.
pub fn resolve_probe_target(project: &Path, path: &str, assets_dir: Option<&str>) -> PathBuf {
    let candidate = Path::new(path);
    if candidate.is_absolute() {
        return candidate.to_path_buf();
    }
    let direct = normalize_joined_path(project, candidate);
    if direct.exists() {
        return direct;
    }
    if let Some(assets_dir) = assets_dir {
        let assets_root = normalize_joined_path(project, assets_dir);
        let under_assets = normalize_joined_path(&assets_root, candidate);
        if under_assets.exists() {
            return under_assets;
        }
    }
    direct
}

/// Whether the isolated probe has a handler for this source format.
pub fn is_probable_media_path(path: &str) -> bool {
    capability(classify_authoring_filename(path)).is_some()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProbeCapability {
    Graph,
    Image,
    Audio,
    Gltf { binary: bool },
    Mesh(&'static str),
    Animation(AnimationSource),
}

// An importer can own several formats with different levels of probe support.
fn capability(classification: Option<SuffixClassification<'static>>) -> Option<ProbeCapability> {
    use ProbeCapability as Probe;
    use nara_asset_core as asset;
    match classification? {
        SuffixClassification::UnsupportedDiscovery { suffix: "ktx2" } => Some(Probe::Image),
        SuffixClassification::Importer {
            importer,
            suffix,
            primary_kind: Some(_),
        } => match importer {
            asset::SHADER_GRAPH_IMPORTER | asset::VFX_GRAPH_IMPORTER => Some(Probe::Graph),
            asset::IMAGE_IMPORTER | asset::HDR_IMAGE_IMPORTER => Some(Probe::Image),
            asset::AUDIO_IMPORTER => Some(Probe::Audio),
            asset::MODEL_IMPORTER => match suffix {
                "glb" | "gltf" => Some(Probe::Gltf {
                    binary: suffix == "glb",
                }),
                "obj" | "ply" | "stl" => Some(Probe::Mesh(suffix)),
                _ => None,
            },
            asset::SPRITE_ANIMATION_IMPORTER | asset::ASEPRITE_IMPORTER => {
                Some(Probe::Animation(AnimationSource::Sprite(suffix)))
            }
            asset::PROPERTY_ANIMATION_IMPORTER
            | asset::ANIMATION_GRAPH_IMPORTER
            | asset::TIMELINE_IMPORTER => Some(Probe::Animation(AnimationSource::Property(suffix))),
            _ => None,
        },
        _ => None,
    }
}

/// Resolves the probe worker executable (`explicit` -> `NARA_PROBE_BIN` -> sibling `nara`).
pub fn resolve_probe_worker_executable(explicit: Option<&Path>) -> Option<PathBuf> {
    if let Some(path) = explicit
        && path.is_file()
    {
        return Some(path.to_path_buf());
    }
    if let Some(env_bin) = env::var_os("NARA_PROBE_BIN").map(PathBuf::from)
        && env_bin.is_file()
    {
        return Some(env_bin);
    }
    let exe_name = format!("nara{}", env::consts::EXE_SUFFIX);
    if let Ok(current) = env::current_exe() {
        let is_nara_cli = current
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.eq_ignore_ascii_case(&exe_name));
        if is_nara_cli && current.is_file() {
            return Some(current);
        }
        if let Some(parent) = current.parent() {
            let sibling = parent.join(&exe_name);
            if sibling.is_file() {
                return Some(sibling);
            }
            if let Some(grandparent) = parent.parent() {
                let candidate = grandparent.join(&exe_name);
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
    }
    None
}

/// Executes an untrusted asset probe inside a parent-enforced isolated subprocess.
pub fn run_isolated_probe(
    worker_exe: &Path,
    worker_args: &[OsString],
    request: &ProbeRequest,
    stop: impl FnMut() -> bool,
) -> ProbeReport {
    let mut partial = empty_report(&request.path, "unknown");
    let Ok(root) = project_root(request) else {
        return invalid_root(partial);
    };
    let target_path = resolve_target_path(request);
    if let Ok(meta) = fs::metadata(&target_path) {
        partial.file_bytes = meta.len();
    }
    let Ok(mut payload) = serde_json::to_vec(request) else {
        partial.status = ProbeStatus::InvalidInput;
        partial.diagnostics.push(diag(
            "nara.probe.invalid_request",
            "error",
            "Failed to encode probe request",
            Some(&request.path),
        ));
        return partial;
    };
    payload.push(b'\n');
    let limits = ProcessLimits {
        memory_bytes: Some(request.limits.max_worker_ram_bytes),
        cpu_time_secs: Some(request.limits.worker_cpu_secs),
        wall_time: Duration::from_secs(request.limits.worker_wall_secs.max(1)),
        max_active_processes: Some(1),
        read_only_fs: true,
        max_stdout_bytes: request.limits.max_report_bytes,
        max_stderr_bytes: MAX_STDERR_BYTES,
    };
    let work_dir = root
        .map(CanonicalPath::into_path_buf)
        .or_else(|| {
            target_path
                .parent()
                .filter(|p| p.is_dir())
                .map(Path::to_path_buf)
        })
        .unwrap_or_else(env::temp_dir);
    let run = match exchange_isolated(
        &work_dir,
        worker_exe,
        worker_args,
        &[],
        &payload,
        &limits,
        stop,
    ) {
        Ok(run) => run,
        Err(error) => {
            partial.status = ProbeStatus::Error;
            partial.diagnostics.push(diag(
                "nara.probe.worker_failed",
                "error",
                format!("Failed to launch isolated probe worker: {error}"),
                Some(&request.path),
            ));
            return partial;
        }
    };

    finish_probe(request, partial, run)
}

fn finish_probe(request: &ProbeRequest, mut partial: ProbeReport, run: IsolatedRun) -> ProbeReport {
    if let Some(breach) = run.breach {
        return report_parent_breach(
            partial,
            &request.limits,
            breach,
            run.peak_memory_bytes,
            run.cpu_time_ms,
        );
    }
    let failure = if !run.status.is_some_and(|status| status.success()) {
        let stderr = String::from_utf8_lossy(&run.stderr[..run.stderr.len().min(1024)]);
        format!(
            "Isolated probe worker exited unexpectedly ({:?}): {}",
            run.status.and_then(|s| s.code()),
            stderr.trim()
        )
    } else {
        match serde_json::from_slice::<ProbeReport>(&run.stdout) {
            Err(error) => format!("Invalid probe worker report: {error}"),
            Ok(report)
                if report.protocol_version != PROBE_PROTOCOL_VERSION
                    || report.protocol_version != request.protocol_version =>
            {
                format!(
                    "Unexpected probe protocol version {} for request version {}",
                    report.protocol_version, request.protocol_version
                )
            }
            Ok(report) if report.path != request.path => {
                "Probe worker returned a different asset path".into()
            }
            Ok(report) => return report,
        }
    };
    partial.status = ProbeStatus::Error;
    partial.diagnostics.push(diag(
        "nara.probe.worker_failed",
        "error",
        failure,
        Some(&request.path),
    ));
    partial
}

fn report_parent_breach(
    mut partial: ProbeReport,
    limits: &ProbeLimits,
    breach: IsolatedBreach,
    peak_memory_bytes: Option<u64>,
    cpu_time_ms: Option<u64>,
) -> ProbeReport {
    let (kind, limit, observed, code, detail) = match breach {
        IsolatedBreach::Memory => (
            ProbeLimitKind::WorkerMemory,
            limits.max_worker_ram_bytes,
            peak_memory_bytes,
            "nara.probe.resource_limit",
            format!(
                "Isolated probe worker exceeded memory cap ({} MiB)",
                limits.max_worker_ram_bytes / (1024 * 1024)
            ),
        ),
        IsolatedBreach::CpuTime => (
            ProbeLimitKind::WorkerCpuTime,
            limits.worker_cpu_secs,
            cpu_time_ms.map(|ms| ms / 1000),
            "nara.probe.resource_limit",
            format!(
                "Isolated probe worker exceeded CPU time cap ({}s)",
                limits.worker_cpu_secs
            ),
        ),
        IsolatedBreach::WallTime => (
            ProbeLimitKind::WorkerWallTime,
            limits.worker_wall_secs,
            Some(limits.worker_wall_secs),
            "nara.probe.resource_limit",
            format!(
                "Isolated probe worker exceeded wallclock cap ({}s)",
                limits.worker_wall_secs
            ),
        ),
        IsolatedBreach::OutputCap => (
            ProbeLimitKind::ReportBytes,
            limits.max_report_bytes as u64,
            Some(limits.max_report_bytes as u64),
            "nara.probe.resource_limit",
            format!(
                "Isolated probe worker report exceeded {} bytes",
                limits.max_report_bytes
            ),
        ),
        IsolatedBreach::Cancelled => {
            partial.status = ProbeStatus::Error;
            partial.diagnostics.push(diag(
                "nara.probe.cancelled",
                "error",
                "Isolated probe was cancelled",
                Some(&partial.path),
            ));
            return partial;
        }
    };
    partial.status = ProbeStatus::ResourceLimit;
    partial.limit_breach = Some(ProbeLimitBreach {
        kind,
        limit,
        observed,
        detail: detail.clone(),
    });
    partial
        .diagnostics
        .push(diag(code, "error", detail, Some(&partial.path)));
    partial
}

/// Entrypoint executed inside the isolated read-only worker subprocess (`nara __probe-worker`).
pub fn execute_probe_worker_stdio() -> io::Result<()> {
    let mut input = Vec::new();
    io::stdin()
        .take((MAX_REQUEST_BYTES + 1) as u64)
        .read_to_end(&mut input)?;
    if input.len() > MAX_REQUEST_BYTES {
        let mut report = empty_report("", "unknown");
        report.status = ProbeStatus::InvalidInput;
        report.diagnostics.push(diag(
            "nara.probe.invalid_request",
            "error",
            "Probe request exceeded maximum input bytes",
            None,
        ));
        return write_report_bounded(report, ProbeLimits::DEFAULT.max_report_bytes);
    }
    let request: ProbeRequest = match serde_json::from_slice(&input) {
        Ok(req) => req,
        Err(error) => {
            let mut report = empty_report("", "unknown");
            report.status = ProbeStatus::InvalidInput;
            report.diagnostics.push(diag(
                "nara.probe.invalid_request",
                "error",
                format!("Invalid probe request JSON: {error}"),
                None,
            ));
            return write_report_bounded(report, ProbeLimits::DEFAULT.max_report_bytes);
        }
    };
    let report = probe_asset_in_process(&request);
    write_report_bounded(report, request.limits.max_report_bytes)
}

fn write_report_bounded(report: ProbeReport, max_bytes: usize) -> io::Result<()> {
    let bytes = bounded_report_line(report, max_bytes)?;
    let mut stdout = io::stdout().lock();
    stdout.write_all(&bytes)?;
    stdout.flush()
}

fn bounded_report_line(mut report: ProbeReport, max_bytes: usize) -> io::Result<Vec<u8>> {
    fn line(report: &ProbeReport) -> io::Result<Vec<u8>> {
        let mut bytes = serde_json::to_vec(report).map_err(io::Error::other)?;
        bytes.push(b'\n');
        Ok(bytes)
    }
    let bytes = line(&report)?;
    if bytes.len() <= max_bytes {
        return Ok(bytes);
    }
    let observed = bytes.len();
    drop(bytes);
    report.status = ProbeStatus::ResourceLimit;
    report.limit_breach = Some(ProbeLimitBreach {
        kind: ProbeLimitKind::ReportBytes,
        limit: max_bytes as u64,
        observed: Some(observed as u64),
        detail: format!("Probe report size ({observed} bytes) exceeded {max_bytes} byte cap"),
    });
    report.diagnostics = vec![diag(
        "nara.probe.resource_limit",
        "error",
        "Probe report exceeded output size cap; returning partial summary.",
        Some(&report.path),
    )];
    report.sprite_animation = None;
    report.animation = None;
    if let Some(model) = &mut report.model {
        model.skeletons.clear();
        model.clips.truncate(16);
        model.material_names.truncate(32);
        model.companion_uris.truncate(16);
    }
    let bytes = line(&report)?;
    if bytes.len() <= max_bytes {
        return Ok(bytes);
    }
    // Keep the exact path for correlation even when no media facts fit.
    let mut minimal = empty_report(&report.path, "unknown");
    minimal.status = ProbeStatus::ResourceLimit;
    minimal.limit_breach = Some(ProbeLimitBreach {
        kind: ProbeLimitKind::ReportBytes,
        limit: max_bytes as u64,
        observed: Some(observed as u64),
        detail: "Probe report exceeded output cap".into(),
    });
    let bytes = line(&minimal)?;
    if bytes.len() > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Probe byte cap cannot fit a minimal report",
        ));
    }
    Ok(bytes)
}

fn project_root(request: &ProbeRequest) -> io::Result<Option<CanonicalPath>> {
    request
        .project_root
        .as_deref()
        .map(|root| {
            let path = CanonicalPath::resolve_existing(Path::new(root))?;
            if !path.is_dir() {
                return Err(io::ErrorKind::NotADirectory.into());
            }
            Ok(path)
        })
        .transpose()
}

fn invalid_root(mut report: ProbeReport) -> ProbeReport {
    report.status = ProbeStatus::InvalidInput;
    report.diagnostics.push(diag(
        "nara.probe.invalid_project_root",
        "error",
        "Project root must resolve to an existing directory",
        Some(&report.path),
    ));
    report
}

/// Layered header-first untrusted asset probe (safe to call in-process for tests or inside worker).
pub fn probe_asset_in_process(request: &ProbeRequest) -> ProbeReport {
    let target = resolve_target_path(request);
    let classification = classify_authoring_filename(&request.path);
    let handler = capability(classification);
    let kind = detect_kind(&request.path, classification);
    let mut report = empty_report(&request.path, &kind);

    if request.protocol_version != PROBE_PROTOCOL_VERSION {
        report.status = ProbeStatus::InvalidInput;
        report.diagnostics.push(diag(
            "nara.probe.protocol_mismatch",
            "error",
            format!(
                "Unsupported probe protocol version {} (expected {PROBE_PROTOCOL_VERSION})",
                request.protocol_version
            ),
            Some(&request.path),
        ));
        return report;
    }

    // Refuse symlink escapes outside project_root when project_root is provided.
    let Ok(root) = project_root(request) else {
        return invalid_root(report);
    };
    if let Some(root) = &root
        && !CanonicalPath::resolve_existing(&target).is_ok_and(|path| root.contains(&path))
    {
        report.status = ProbeStatus::InvalidInput;
        report.diagnostics.push(diag(
            "nara.probe.path_outside_root",
            "error",
            "Target asset path escapes the declared project root",
            Some(&request.path),
        ));
        return report;
    }

    let meta = match fs::metadata(&target) {
        Ok(meta) if meta.is_file() => meta,
        Ok(_) => {
            report.status = ProbeStatus::InvalidInput;
            report.diagnostics.push(diag(
                "nara.probe.not_a_file",
                "error",
                "Target path is not a regular file",
                Some(&request.path),
            ));
            return report;
        }
        Err(error) => {
            report.status = ProbeStatus::Error;
            report.diagnostics.push(diag(
                "nara.probe.read_error",
                "error",
                format!("Could not stat asset: {error}"),
                Some(&request.path),
            ));
            return report;
        }
    };
    report.file_bytes = meta.len();
    report.closure_bytes = meta.len();
    report.closure_files = 1;

    if meta.len() > request.limits.max_main_file_bytes {
        return fail_limit(
            report,
            ProbeLimitKind::MainFileBytes,
            request.limits.max_main_file_bytes,
            Some(meta.len()),
            format!(
                "Asset size ({} bytes) exceeds main file cap ({} bytes)",
                meta.len(),
                request.limits.max_main_file_bytes
            ),
        );
    }

    #[cfg(feature = "delivery")]
    if handler == Some(ProbeCapability::Graph) {
        use nara_cook::graphs;
        // The isolated worker never opens companions outside the single-file request.
        match read_prefix(&target, graphs::SOURCE_LIMIT + 1) {
            Ok(bytes) => {
                if let Err(e) = graphs::compile(&report.detected_kind, &request.path, &bytes, None)
                {
                    if e.code == "nara.graph.dependency" {
                        report.diagnostics.push(diag(
                            &e.code,
                            "warning",
                            e.to_string(),
                            Some(&e.asset),
                        ));
                    } else {
                        report.status = ProbeStatus::InvalidInput;
                        report.diagnostics.push(diag(
                            &e.code,
                            "error",
                            e.to_string(),
                            Some(&e.asset),
                        ));
                    }
                }
            }
            Err(e) => {
                report.status = ProbeStatus::Error;
                report.diagnostics.push(diag(
                    "nara.graph.read",
                    "error",
                    e.to_string(),
                    Some(&request.path),
                ));
            }
        }
        return report;
    }
    match handler {
        Some(ProbeCapability::Image) => probe_image(&target, &request.limits, report),
        Some(ProbeCapability::Audio) => probe_audio(&target, report),
        Some(ProbeCapability::Gltf { binary }) => {
            probe_gltf_or_glb(&target, request, root, binary, report)
        }
        Some(ProbeCapability::Mesh(format)) => {
            probe_mesh_container(&target, format, &request.limits, report)
        }
        Some(ProbeCapability::Animation(source)) => {
            probe_animation(&target, &request.limits, report, source)
        }
        Some(ProbeCapability::Graph) | None => report,
    }
}

fn resolve_target_path(request: &ProbeRequest) -> PathBuf {
    let raw = PathBuf::from(&request.path);
    if raw.is_absolute() {
        raw
    } else if let Some(root) = &request.project_root {
        join_native_path(Path::new(root), raw)
    } else {
        raw
    }
}

fn detect_kind(path: &str, classification: Option<SuffixClassification<'_>>) -> String {
    if let Some(classification) = classification {
        return match classification {
            SuffixClassification::Importer { importer, .. } => importer.to_owned(),
            SuffixClassification::RequiresExplicitMeta { suffix, .. } => {
                format!("ambiguous.{suffix}")
            }
            SuffixClassification::UnsupportedDiscovery { suffix } => format!("external.{suffix}"),
        };
    }
    path.rsplit('.')
        .next()
        .map(|ext| format!("raw.{}", ext.to_ascii_lowercase()))
        .unwrap_or_else(|| "unknown".into())
}

fn empty_report(path: &str, kind: &str) -> ProbeReport {
    ProbeReport {
        protocol_version: PROBE_PROTOCOL_VERSION,
        status: ProbeStatus::Ok,
        path: path.to_owned(),
        detected_kind: kind.to_owned(),
        file_bytes: 0,
        closure_bytes: 0,
        closure_files: 0,
        limit_breach: None,
        model: None,
        image: None,
        audio: None,
        sprite_animation: None,
        animation: None,
        diagnostics: Vec::new(),
    }
}

fn diag(
    code: &str,
    severity: &str,
    message: impl Into<String>,
    path: Option<&str>,
) -> ProbeDiagnostic {
    ProbeDiagnostic {
        code: code.to_owned(),
        severity: severity.to_owned(),
        message: message.into(),
        path: path.map(str::to_owned),
    }
}

fn fail_limit(
    mut report: ProbeReport,
    kind: ProbeLimitKind,
    limit: u64,
    observed: Option<u64>,
    detail: String,
) -> ProbeReport {
    report.status = ProbeStatus::ResourceLimit;
    report.limit_breach = Some(ProbeLimitBreach {
        kind,
        limit,
        observed,
        detail: detail.clone(),
    });
    report.diagnostics.push(diag(
        "nara.probe.resource_limit",
        "error",
        detail,
        Some(&report.path),
    ));
    report
}

fn read_prefix(path: &Path, cap: usize) -> io::Result<Vec<u8>> {
    let file = File::open(path)?;
    let mut buf = Vec::with_capacity(cap.min(64 * 1024));
    file.take(cap as u64).read_to_end(&mut buf)?;
    Ok(buf)
}

fn probe_image(path: &Path, limits: &ProbeLimits, mut report: ProbeReport) -> ProbeReport {
    let header_bytes = match read_prefix(path, 65_536) {
        Ok(b) => b,
        Err(error) => {
            report.status = ProbeStatus::Error;
            report.diagnostics.push(diag(
                "nara.probe.read_error",
                "error",
                format!("Failed to read image header: {error}"),
                Some(&report.path),
            ));
            return report;
        }
    };
    let parsed = parse_image_header(&header_bytes);
    if let Some(facts) = parsed.clone() {
        report.image = Some(facts);
    }
    let is_hdr = matches!(
        parsed.as_ref().map(|facts| facts.format.as_str()),
        Some("hdr" | "exr")
    ) || report.detected_kind == nara_asset_core::HDR_IMAGE_IMPORTER;
    let image_byte_cap = if is_hdr && limits.max_image_bytes == ProbeLimits::DEFAULT.max_image_bytes
    {
        limits.max_main_file_bytes
    } else {
        limits.max_image_bytes
    };
    if report.file_bytes > image_byte_cap {
        let observed = report.file_bytes;
        return fail_limit(
            report,
            ProbeLimitKind::ImageBytes,
            image_byte_cap,
            Some(observed),
            format!(
                "Image file size ({observed} bytes) exceeds image cap ({image_byte_cap} bytes)"
            ),
        );
    }
    let Some(facts) = parsed else {
        report.status = ProbeStatus::InvalidInput;
        report.diagnostics.push(diag(
            "nara.probe.invalid_image_header",
            "error",
            "Could not parse image container header (PNG/KTX2/JPEG/WebP/HDR/EXR)",
            Some(&report.path),
        ));
        return report;
    };
    if facts.width == 0 || facts.height == 0 {
        report.status = ProbeStatus::InvalidInput;
        report.diagnostics.push(diag(
            "nara.probe.invalid_image_header",
            "error",
            "Image reports zero width or height",
            Some(&report.path),
        ));
        return report;
    }
    if facts.width > limits.max_image_dimension || facts.height > limits.max_image_dimension {
        let max_dim = u64::from(facts.width.max(facts.height));
        return fail_limit(
            report,
            ProbeLimitKind::ImageDimension,
            u64::from(limits.max_image_dimension),
            Some(max_dim),
            format!(
                "Image dimensions {}x{} exceed max dimension {}",
                facts.width, facts.height, limits.max_image_dimension
            ),
        );
    }
    if facts.texels > limits.max_image_texels {
        return fail_limit(
            report,
            ProbeLimitKind::ImageTexels,
            limits.max_image_texels,
            Some(facts.texels),
            format!(
                "Image texel count {} exceeds cap {}",
                facts.texels, limits.max_image_texels
            ),
        );
    }
    let bpp = u64::from(facts.channels.unwrap_or(4))
        * u64::from(facts.bit_depth.unwrap_or(8).div_ceil(8));
    let decoded = facts.texels.saturating_mul(bpp.max(1));
    if decoded > limits.max_decoded_buffer_bytes {
        return fail_limit(
            report,
            ProbeLimitKind::DecodedBuffers,
            limits.max_decoded_buffer_bytes,
            Some(decoded),
            format!(
                "Decoded image buffer ({decoded} bytes) exceeds cap ({} bytes)",
                limits.max_decoded_buffer_bytes
            ),
        );
    }
    report
}

fn parse_image_header(bytes: &[u8]) -> Option<ProbeImageFacts> {
    // PNG: 8-byte signature + IHDR chunk (length 13, "IHDR", width u32 BE, height u32 BE, bit_depth, color_type)
    if bytes.len() >= 26 && &bytes[0..8] == b"\x89PNG\r\n\x1a\n" && &bytes[12..16] == b"IHDR" {
        let width = u32::from_be_bytes(bytes[16..20].try_into().ok()?);
        let height = u32::from_be_bytes(bytes[20..24].try_into().ok()?);
        let bit_depth = bytes[24];
        let channels = match bytes[25] {
            0 => 1,
            2 => 3,
            3 => 1,
            4 => 2,
            6 => 4,
            _ => 4,
        };
        return Some(ProbeImageFacts {
            format: "png".into(),
            width,
            height,
            texels: u64::from(width) * u64::from(height),
            channels: Some(channels),
            bit_depth: Some(bit_depth),
            mip_levels: Some(1),
        });
    }
    // KTX2: 12-byte magic + vkFormat(4) + typeSize(4) + pixelWidth(4) + pixelHeight(4) + pixelDepth(4) + layerCount(4) + faceCount(4) + levelCount(4)
    if bytes.len() >= 44 && &bytes[0..12] == b"\xabKTX 20\xbb\r\n\x1a\n" {
        let width = u32::from_le_bytes(bytes[20..24].try_into().ok()?);
        let height = u32::from_le_bytes(bytes[24..28].try_into().ok()?).max(1);
        let mips = u32::from_le_bytes(bytes[40..44].try_into().ok()?).max(1);
        return Some(ProbeImageFacts {
            format: "ktx2".into(),
            width,
            height,
            texels: u64::from(width) * u64::from(height),
            channels: Some(4),
            bit_depth: Some(8),
            mip_levels: Some(mips),
        });
    }
    // WebP: RIFF....WEBP + VP8 / VP8L / VP8X
    if bytes.len() >= 30 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        let chunk = &bytes[12..16];
        let dims = if chunk == b"VP8X" {
            let w = 1
                + (u32::from(bytes[24])
                    | (u32::from(bytes[25]) << 8)
                    | (u32::from(bytes[26]) << 16));
            let h = 1
                + (u32::from(bytes[27])
                    | (u32::from(bytes[28]) << 8)
                    | (u32::from(bytes[29]) << 16));
            Some((w, h, 4))
        } else if chunk == b"VP8L" && bytes[20] == 0x2f {
            let bits = u32::from_le_bytes(bytes[21..25].try_into().ok()?);
            let w = (bits & 0x3FFF) + 1;
            let h = ((bits >> 14) & 0x3FFF) + 1;
            Some((w, h, 4))
        } else if chunk == b"VP8 " && &bytes[23..26] == b"\x9d\x01\x2a" {
            let w = u32::from(u16::from_le_bytes(bytes[26..28].try_into().ok()?) & 0x3FFF);
            let h = u32::from(u16::from_le_bytes(bytes[28..30].try_into().ok()?) & 0x3FFF);
            Some((w, h, 3))
        } else {
            None
        };
        if let Some((width, height, channels)) = dims {
            return Some(ProbeImageFacts {
                format: "webp".into(),
                width,
                height,
                texels: u64::from(width) * u64::from(height),
                channels: Some(channels),
                bit_depth: Some(8),
                mip_levels: Some(1),
            });
        }
    }
    // JPEG: SOI (FF D8), scan for SOF0..SOF3 / SOF5..SOF7 / SOF9..SOF11 / SOF13..SOF15
    if bytes.len() >= 12 && bytes[0] == 0xFF && bytes[1] == 0xD8 {
        let mut i = 2usize;
        while i + 4 < bytes.len() {
            if bytes[i] != 0xFF {
                i += 1;
                continue;
            }
            while i < bytes.len() && bytes[i] == 0xFF {
                i += 1;
            }
            if i >= bytes.len() {
                break;
            }
            let marker = bytes[i];
            i += 1;
            if marker == 0xD9 || marker == 0xDA {
                break;
            }
            if i + 2 > bytes.len() {
                break;
            }
            let seg_len = u16::from_be_bytes([bytes[i], bytes[i + 1]]) as usize;
            if seg_len < 2 || i + seg_len > bytes.len() {
                break;
            }
            let is_sof = matches!(
                marker,
                0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF
            );
            if is_sof && seg_len >= 8 {
                let bit_depth = bytes[i + 2];
                let height = u32::from(u16::from_be_bytes([bytes[i + 3], bytes[i + 4]]));
                let width = u32::from(u16::from_be_bytes([bytes[i + 5], bytes[i + 6]]));
                let channels = bytes[i + 7];
                return Some(ProbeImageFacts {
                    format: "jpeg".into(),
                    width,
                    height,
                    texels: u64::from(width) * u64::from(height),
                    channels: Some(channels),
                    bit_depth: Some(bit_depth),
                    mip_levels: Some(1),
                });
            }
            i += seg_len;
        }
    }
    // Radiance HDR: "#?RADIANCE" or "#?RGBE", header attributes until blank line, then "-Y H +X W".
    if bytes.starts_with(b"#?RADIANCE") || bytes.starts_with(b"#?RGBE") {
        let mut pos = 0usize;
        let next_line = |pos: &mut usize| -> Option<&[u8]> {
            if *pos >= bytes.len() {
                return None;
            }
            let start = *pos;
            let rel = bytes[start..].iter().position(|&b| b == b'\n')?;
            *pos = start + rel + 1;
            let mut line = &bytes[start..start + rel];
            if line.ends_with(b"\r") {
                line = &line[..line.len() - 1];
            }
            Some(line)
        };
        let _sig = next_line(&mut pos)?;
        loop {
            let line = next_line(&mut pos)?;
            if line.is_empty() {
                break;
            }
        }
        let dims = std::str::from_utf8(next_line(&mut pos)?).ok()?;
        let mut parts = dims.split_whitespace();
        let tag1 = parts.next()?;
        let val1: u32 = parts.next()?.parse().ok()?;
        let tag2 = parts.next()?;
        let val2: u32 = parts.next()?.parse().ok()?;
        let (width, height) = match (tag1, tag2) {
            ("-Y" | "+Y", "+X" | "-X") => (val2, val1),
            ("+X" | "-X", "-Y" | "+Y") => (val1, val2),
            _ => return None,
        };
        return Some(ProbeImageFacts {
            format: "hdr".into(),
            width,
            height,
            texels: u64::from(width) * u64::from(height),
            channels: Some(4),
            bit_depth: Some(16),
            mip_levels: Some(1),
        });
    }
    // OpenEXR: magic 76 2F 31 01 + version u32 LE + null-terminated attributes containing displayWindow/dataWindow.
    if bytes.len() >= 8 && bytes[0..4] == [0x76, 0x2F, 0x31, 0x01] {
        let version = u32::from_le_bytes(bytes[4..8].try_into().ok()?);
        if (version & 0xFF) != 2 || (version & 0x800) != 0 {
            return None;
        }
        let mut pos = 8usize;
        let mut display_dims: Option<(u32, u32)> = None;
        let mut data_dims: Option<(u32, u32)> = None;
        let parse_box2i = |payload: &[u8]| -> Option<(u32, u32)> {
            if payload.len() != 16 {
                return None;
            }
            let x_min = i32::from_le_bytes(payload[0..4].try_into().ok()?);
            let y_min = i32::from_le_bytes(payload[4..8].try_into().ok()?);
            let x_max = i32::from_le_bytes(payload[8..12].try_into().ok()?);
            let y_max = i32::from_le_bytes(payload[12..16].try_into().ok()?);
            let w = i64::from(x_max)
                .checked_sub(i64::from(x_min))?
                .checked_add(1)?;
            let h = i64::from(y_max)
                .checked_sub(i64::from(y_min))?
                .checked_add(1)?;
            if w <= 0 || h <= 0 {
                return None;
            }
            Some((
                u32::try_from(w).unwrap_or(u32::MAX),
                u32::try_from(h).unwrap_or(u32::MAX),
            ))
        };
        while pos < bytes.len() {
            if bytes[pos] == 0 {
                break;
            }
            let name_end = pos + bytes[pos..].iter().position(|&b| b == 0)?;
            let name = &bytes[pos..name_end];
            pos = name_end + 1;
            let type_end = pos + bytes[pos..].iter().position(|&b| b == 0)?;
            let attr_type = &bytes[pos..type_end];
            pos = type_end + 1;
            if pos + 4 > bytes.len() {
                return None;
            }
            let len =
                usize::try_from(i32::from_le_bytes(bytes[pos..pos + 4].try_into().ok()?)).ok()?;
            pos += 4;
            let payload_end = pos.checked_add(len)?;
            if payload_end > bytes.len() {
                return None;
            }
            let payload = &bytes[pos..payload_end];
            pos = payload_end;
            if name == b"displayWindow" && attr_type == b"box2i" {
                display_dims = Some(parse_box2i(payload)?);
            } else if name == b"dataWindow" && attr_type == b"box2i" {
                data_dims = Some(parse_box2i(payload)?);
            }
        }
        let (dw, dh) = display_dims?;
        let (width, height) = match data_dims {
            Some((w, h)) => (dw.max(w), dh.max(h)),
            None => (dw, dh),
        };
        return Some(ProbeImageFacts {
            format: "exr".into(),
            width,
            height,
            texels: u64::from(width).saturating_mul(u64::from(height)),
            channels: Some(4),
            bit_depth: Some(16),
            mip_levels: Some(1),
        });
    }
    None
}

fn probe_audio(path: &Path, mut report: ProbeReport) -> ProbeReport {
    let bytes = match read_prefix(path, 65_536) {
        Ok(b) => b,
        Err(error) => {
            report.status = ProbeStatus::Error;
            report.diagnostics.push(diag(
                "nara.probe.read_error",
                "error",
                format!("Failed to read audio header: {error}"),
                Some(&report.path),
            ));
            return report;
        }
    };
    if bytes.len() >= 44 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WAVE" {
        let mut i = 12usize;
        let mut channels = None;
        let mut sample_rate = None;
        let mut bits = None;
        let mut byte_rate = None;
        let mut data_bytes = None;
        while i + 8 <= bytes.len() {
            let chunk_id = &bytes[i..i + 4];
            let chunk_size =
                u32::from_le_bytes(bytes[i + 4..i + 8].try_into().unwrap_or([0; 4])) as usize;
            let body_start = i + 8;
            if chunk_id == b"fmt " && body_start + 16 <= bytes.len() {
                channels = Some(u16::from_le_bytes([
                    bytes[body_start + 2],
                    bytes[body_start + 3],
                ]));
                sample_rate = Some(u32::from_le_bytes(
                    bytes[body_start + 4..body_start + 8]
                        .try_into()
                        .unwrap_or([0; 4]),
                ));
                byte_rate = Some(u32::from_le_bytes(
                    bytes[body_start + 8..body_start + 12]
                        .try_into()
                        .unwrap_or([0; 4]),
                ));
                bits = Some(u16::from_le_bytes([
                    bytes[body_start + 14],
                    bytes[body_start + 15],
                ]));
            } else if chunk_id == b"data" {
                data_bytes = Some(chunk_size as u64);
                break;
            }
            let advance = 8usize
                .saturating_add(chunk_size)
                .saturating_add(chunk_size & 1);
            if advance == 0 {
                break;
            }
            i = i.saturating_add(advance);
        }
        let duration_seconds = match (data_bytes, byte_rate) {
            (Some(data), Some(rate)) if rate > 0 => Some(data as f32 / rate as f32),
            _ => None,
        };
        report.audio = Some(ProbeAudioFacts {
            format: "wav".into(),
            channels,
            sample_rate,
            bits_per_sample: bits,
            duration_seconds,
        });
        return report;
    }
    if bytes.len() >= 28 && &bytes[0..4] == b"OggS" {
        let segs = usize::from(bytes[26]);
        let payload_start = 27 + segs;
        if bytes.len() >= payload_start + 19
            && &bytes[payload_start..payload_start + 8] == b"OpusHead"
        {
            let channels = u16::from(bytes[payload_start + 9]);
            let sample_rate = u32::from_le_bytes(
                bytes[payload_start + 12..payload_start + 16]
                    .try_into()
                    .unwrap_or([0; 4]),
            );
            report.audio = Some(ProbeAudioFacts {
                format: "opus".into(),
                channels: Some(channels),
                sample_rate: Some(if sample_rate == 0 {
                    48_000
                } else {
                    sample_rate
                }),
                bits_per_sample: None,
                duration_seconds: None,
            });
            return report;
        }
        if bytes.len() >= payload_start + 16
            && &bytes[payload_start..payload_start + 7] == b"\x01vorbis"
        {
            let channels = u16::from(bytes[payload_start + 11]);
            let sample_rate = u32::from_le_bytes(
                bytes[payload_start + 12..payload_start + 16]
                    .try_into()
                    .unwrap_or([0; 4]),
            );
            report.audio = Some(ProbeAudioFacts {
                format: "ogg_vorbis".into(),
                channels: Some(channels),
                sample_rate: Some(sample_rate),
                bits_per_sample: None,
                duration_seconds: None,
            });
            return report;
        }
        report.audio = Some(ProbeAudioFacts {
            format: "ogg".into(),
            channels: None,
            sample_rate: None,
            bits_per_sample: None,
            duration_seconds: None,
        });
        return report;
    }
    report.status = ProbeStatus::InvalidInput;
    report.diagnostics.push(diag(
        "nara.probe.invalid_audio_header",
        "error",
        "Unrecognized audio header (expected WAV/Ogg Vorbis/Opus)",
        Some(&report.path),
    ));
    report
}

fn check_json_depth(bytes: &[u8], max_depth: usize) -> Result<usize, usize> {
    let mut depth = 0usize;
    let mut max_seen = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    for &b in bytes {
        if in_string {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_string = false;
            }
            continue;
        }
        match b {
            b'"' => in_string = true,
            b'{' | b'[' => {
                depth += 1;
                max_seen = max_seen.max(depth);
                if depth > max_depth {
                    return Err(depth);
                }
            }
            b'}' | b']' => {
                depth = depth.saturating_sub(1);
            }
            _ => {}
        }
    }
    Ok(max_seen)
}

fn invalid_glb(mut report: ProbeReport, reason: impl Into<String>) -> ProbeReport {
    report.status = ProbeStatus::InvalidInput;
    report.diagnostics.push(diag(
        "nara.probe.invalid_glb",
        "error",
        reason,
        Some(&report.path),
    ));
    report
}

fn probe_gltf_or_glb(
    path: &Path,
    request: &ProbeRequest,
    root: Option<CanonicalPath>,
    is_glb: bool,
    mut report: ProbeReport,
) -> ProbeReport {
    let limits = &request.limits;
    let mut container = None;
    let json_bytes = if is_glb {
        let mut file = match File::open(path) {
            Ok(f) => f,
            Err(error) => {
                report.status = ProbeStatus::Error;
                report.diagnostics.push(diag(
                    "nara.probe.read_error",
                    "error",
                    format!("Could not open GLB: {error}"),
                    Some(&report.path),
                ));
                return report;
            }
        };
        let mut header = [0u8; 20];
        if let Err(error) = file.read_exact(&mut header) {
            report.status = ProbeStatus::InvalidInput;
            report.diagnostics.push(diag(
                "nara.probe.invalid_glb",
                "error",
                format!("Truncated GLB header: {error}"),
                Some(&report.path),
            ));
            return report;
        }
        if &header[0..4] != b"glTF" {
            report.status = ProbeStatus::InvalidInput;
            report.diagnostics.push(diag(
                "nara.probe.invalid_glb",
                "error",
                "Invalid GLB magic bytes (expected 'glTF')",
                Some(&report.path),
            ));
            return report;
        }
        let version = u32::from_le_bytes(header[4..8].try_into().unwrap());
        let chunk_len = u32::from_le_bytes(header[12..16].try_into().unwrap()) as usize;
        let chunk_type = &header[16..20];
        if version != 2 || chunk_type != b"JSON" {
            report.status = ProbeStatus::InvalidInput;
            report.diagnostics.push(diag(
                "nara.probe.invalid_glb",
                "error",
                format!("Unsupported GLB version ({version}) or non-JSON leading chunk"),
                Some(&report.path),
            ));
            return report;
        }
        let total = u64::from(u32::from_le_bytes(header[8..12].try_into().unwrap()));
        if total != report.file_bytes
            || !total.is_multiple_of(4)
            || !chunk_len.is_multiple_of(4)
            || (chunk_len as u64)
                .checked_add(20)
                .is_none_or(|end| end > total)
        {
            return invalid_glb(report, "Inconsistent GLB header or JSON chunk length");
        }
        if chunk_len > limits.max_gltf_json_bytes {
            return fail_limit(
                report,
                ProbeLimitKind::GltfJsonBytes,
                limits.max_gltf_json_bytes as u64,
                Some(chunk_len as u64),
                format!(
                    "GLB JSON chunk ({chunk_len} bytes) exceeds cap ({} bytes)",
                    limits.max_gltf_json_bytes
                ),
            );
        }
        let mut buf = vec![0u8; chunk_len];
        if let Err(error) = file.read_exact(&mut buf) {
            report.status = ProbeStatus::InvalidInput;
            report.diagnostics.push(diag(
                "nara.probe.invalid_glb",
                "error",
                format!("Truncated GLB JSON chunk: {error}"),
                Some(&report.path),
            ));
            return report;
        }
        container = Some(file);
        buf
    } else {
        if report.file_bytes as usize > limits.max_gltf_json_bytes {
            let observed = report.file_bytes;
            return fail_limit(
                report,
                ProbeLimitKind::GltfJsonBytes,
                limits.max_gltf_json_bytes as u64,
                Some(observed),
                format!(
                    "glTF JSON file ({observed} bytes) exceeds cap ({} bytes)",
                    limits.max_gltf_json_bytes
                ),
            );
        }
        match fs::read(path) {
            Ok(b) => b,
            Err(error) => {
                report.status = ProbeStatus::Error;
                report.diagnostics.push(diag(
                    "nara.probe.read_error",
                    "error",
                    format!("Could not read glTF: {error}"),
                    Some(&report.path),
                ));
                return report;
            }
        }
    };

    if let Err(depth) = check_json_depth(&json_bytes, limits.max_gltf_json_depth) {
        return fail_limit(
            report,
            ProbeLimitKind::GltfJsonDepth,
            limits.max_gltf_json_depth as u64,
            Some(depth as u64),
            format!(
                "glTF JSON nesting depth ({depth}) exceeds cap ({})",
                limits.max_gltf_json_depth
            ),
        );
    }

    let doc: Value = match serde_json::from_slice(&json_bytes) {
        Ok(v) => v,
        Err(error) => {
            report.status = ProbeStatus::InvalidInput;
            report.diagnostics.push(diag(
                "nara.probe.invalid_gltf_json",
                "error",
                format!("Malformed glTF JSON: {error}"),
                Some(&report.path),
            ));
            return report;
        }
    };

    let bin = match container {
        Some(file) => match gltf::glb_bin(file, &doc) {
            Ok(bin) => bin,
            Err(e) => return invalid_glb(report, e.to_string()),
        },
        None => None,
    };
    let gltf_version = doc
        .get("asset")
        .and_then(|a| a.get("version"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let scenes = doc.get("scenes").and_then(Value::as_array);
    let nodes = doc.get("nodes").and_then(Value::as_array);
    let meshes = doc.get("meshes").and_then(Value::as_array);
    let materials = doc.get("materials").and_then(Value::as_array);
    let textures = doc.get("textures").and_then(Value::as_array);
    let skins = doc.get("skins").and_then(Value::as_array);
    let accessors = doc.get("accessors").and_then(Value::as_array);
    let buffers = doc.get("buffers").and_then(Value::as_array);
    let images = doc.get("images").and_then(Value::as_array);
    let animations = doc.get("animations").and_then(Value::as_array);

    let node_count = nodes.map_or(0, Vec::len);
    let mesh_count = meshes.map_or(0, Vec::len);
    let mut facts = ProbeModelFacts {
        format: if is_glb { "glb".into() } else { "gltf".into() },
        gltf_version,
        scene_count: scenes.map_or(0, Vec::len),
        node_count,
        mesh_count,
        primitive_count: 0,
        material_count: materials.map_or(0, Vec::len),
        texture_count: textures.map_or(0, Vec::len),
        skin_count: skins.map_or(0, Vec::len),
        vertex_count: 0,
        index_count: 0,
        triangle_count: 0,
        bounds_min: None,
        bounds_max: None,
        skeletons: Vec::new(),
        clips: Vec::new(),
        material_names: materials
            .into_iter()
            .flatten()
            .enumerate()
            .map(|(idx, m)| {
                m.get("name")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("material_{idx}"))
            })
            .collect(),
        companion_uris: Vec::new(),
        ..Default::default()
    };

    // Enforce node count before deep traversal.
    if node_count > limits.max_gltf_nodes {
        report.model = Some(facts);
        return fail_limit(
            report,
            ProbeLimitKind::GltfNodes,
            limits.max_gltf_nodes as u64,
            Some(node_count as u64),
            format!(
                "glTF node count ({node_count}) exceeds cap ({})",
                limits.max_gltf_nodes
            ),
        );
    }

    // Check companion closure (external buffers & images) strictly inside root.
    let base_dir = path.parent().unwrap_or_else(|| Path::new("."));
    let root_canon = root.or_else(|| {
        CanonicalPath::resolve_existing(path)
            .ok()?
            .parent()
            .and_then(|parent| CanonicalPath::resolve_existing(parent).ok())
    });
    let mut seen_companions = BTreeSet::new();
    let mut decoded_buffer_bytes = 0u64;
    if let Some(buffers) = buffers {
        for buf in buffers {
            let declared = buf.get("byteLength").and_then(Value::as_u64).unwrap_or(0);
            decoded_buffer_bytes = decoded_buffer_bytes.saturating_add(declared);
            if let Some(uri) = buf.get("uri").and_then(Value::as_str)
                && !uri.starts_with("data:")
            {
                seen_companions.insert(uri.to_owned());
            }
        }
    }
    if let Some(images) = images {
        for img in images {
            if let Some(uri) = img.get("uri").and_then(Value::as_str)
                && !uri.starts_with("data:")
            {
                seen_companions.insert(uri.to_owned());
            }
        }
    }
    facts.companion_uris = seen_companions.iter().cloned().collect();
    for uri in &seen_companions {
        if report.closure_files >= limits.max_closure_files {
            report.model = Some(facts);
            return fail_limit(
                report,
                ProbeLimitKind::ClosureFiles,
                limits.max_closure_files as u64,
                Some((seen_companions.len() + 1) as u64),
                format!(
                    "glTF companion closure exceeds {} files",
                    limits.max_closure_files
                ),
            );
        }
        if is_unsafe_companion_uri(uri) {
            report.diagnostics.push(diag(
                "nara.probe.unsafe_companion_uri",
                "warning",
                format!("Ignoring unsafe companion URI '{uri}'"),
                Some(&report.path),
            ));
            continue;
        }
        let candidate = normalize_joined_path(base_dir, uri);
        if let (Some(root), Ok(canon)) = (&root_canon, CanonicalPath::resolve_existing(&candidate))
            && !root.contains(&canon)
        {
            report.diagnostics.push(diag(
                "nara.probe.unsafe_companion_uri",
                "warning",
                format!("Companion '{uri}' escapes allowed root"),
                Some(&report.path),
            ));
            continue;
        }
        if let Ok(meta) = fs::metadata(&candidate)
            && meta.is_file()
        {
            report.closure_files += 1;
            report.closure_bytes = report.closure_bytes.saturating_add(meta.len());
            if report.closure_bytes > limits.max_closure_bytes {
                let observed = report.closure_bytes;
                report.model = Some(facts);
                return fail_limit(
                    report,
                    ProbeLimitKind::ClosureBytes,
                    limits.max_closure_bytes,
                    Some(observed),
                    format!(
                        "Asset closure ({observed} bytes) exceeds cap ({} bytes)",
                        limits.max_closure_bytes
                    ),
                );
            }
        }
    }

    if decoded_buffer_bytes > limits.max_decoded_buffer_bytes {
        report.model = Some(facts);
        return fail_limit(
            report,
            ProbeLimitKind::DecodedBuffers,
            limits.max_decoded_buffer_bytes,
            Some(decoded_buffer_bytes),
            format!(
                "Declared glTF buffer bytes ({decoded_buffer_bytes}) exceed cap ({})",
                limits.max_decoded_buffer_bytes
            ),
        );
    }

    // Inspect meshes, primitives, vertices, indices, and conservative POSITION bounds.
    let accessor_count_at = |idx: usize| -> u64 {
        accessors
            .and_then(|arr| arr.get(idx))
            .and_then(|acc| acc.get("count"))
            .and_then(Value::as_u64)
            .unwrap_or(0)
    };
    let mut bounds_min = [f32::INFINITY; 3];
    let mut bounds_max = [f32::NEG_INFINITY; 3];
    let mut has_bounds = false;
    if let Some(meshes) = meshes {
        for mesh in meshes {
            let Some(prims) = mesh.get("primitives").and_then(Value::as_array) else {
                continue;
            };
            for prim in prims {
                facts.primitive_count += 1;
                if facts.primitive_count > limits.max_gltf_primitives {
                    let observed = facts.primitive_count as u64;
                    report.model = Some(facts);
                    return fail_limit(
                        report,
                        ProbeLimitKind::GltfPrimitives,
                        limits.max_gltf_primitives as u64,
                        Some(observed),
                        format!(
                            "glTF primitive count ({observed}) exceeds cap ({})",
                            limits.max_gltf_primitives
                        ),
                    );
                }
                let pos_idx = prim
                    .get("attributes")
                    .and_then(|a| a.get("POSITION"))
                    .and_then(Value::as_u64)
                    .map(|v| v as usize);
                let prim_verts = pos_idx.map_or(0, accessor_count_at);
                facts.vertex_count = facts.vertex_count.saturating_add(prim_verts);
                if facts.vertex_count > limits.max_gltf_vertices {
                    let observed = facts.vertex_count;
                    report.model = Some(facts);
                    return fail_limit(
                        report,
                        ProbeLimitKind::GltfVertices,
                        limits.max_gltf_vertices,
                        Some(observed),
                        format!(
                            "glTF vertex count ({observed}) exceeds cap ({})",
                            limits.max_gltf_vertices
                        ),
                    );
                }
                if let Some(acc) = pos_idx.and_then(|i| accessors.and_then(|a| a.get(i)))
                    && let (Some(mn), Some(mx)) = (
                        vec3_from_json(acc.get("min")),
                        vec3_from_json(acc.get("max")),
                    )
                {
                    for axis in 0..3 {
                        bounds_min[axis] = bounds_min[axis].min(mn[axis]);
                        bounds_max[axis] = bounds_max[axis].max(mx[axis]);
                    }
                    has_bounds = true;
                }
                let prim_indices = prim
                    .get("indices")
                    .and_then(Value::as_u64)
                    .map(|idx| accessor_count_at(idx as usize))
                    .unwrap_or(0);
                facts.index_count = facts.index_count.saturating_add(prim_indices);
                if facts.index_count > limits.max_gltf_indices {
                    let observed = facts.index_count;
                    report.model = Some(facts);
                    return fail_limit(
                        report,
                        ProbeLimitKind::GltfIndices,
                        limits.max_gltf_indices,
                        Some(observed),
                        format!(
                            "glTF index count ({observed}) exceeds cap ({})",
                            limits.max_gltf_indices
                        ),
                    );
                }
                let mode = prim.get("mode").and_then(Value::as_u64).unwrap_or(4);
                let count = if prim_indices > 0 {
                    prim_indices
                } else {
                    prim_verts
                };
                let tris = match mode {
                    4 => count / 3,
                    5 | 6 => count.saturating_sub(2),
                    _ => 0,
                };
                facts.triangle_count = facts.triangle_count.saturating_add(tris);
            }
        }
    }
    if has_bounds && bounds_min.iter().chain(&bounds_max).all(|v| v.is_finite()) {
        facts.bounds_min = Some(bounds_min);
        facts.bounds_max = Some(bounds_max);
    }

    // Build parent table for skeleton & root-motion inspection.
    let mut parent_of = vec![None; node_count];
    if let Some(nodes) = nodes {
        for (parent_idx, node) in nodes.iter().enumerate() {
            if let Some(children) = node.get("children").and_then(Value::as_array) {
                for child in children {
                    if let Some(c) = child.as_u64().map(|v| v as usize)
                        && c < node_count
                    {
                        parent_of[c] = Some(parent_idx);
                    }
                }
            }
        }
    }

    let mut root_joint_nodes = BTreeSet::new();
    if let Some(skins) = skins {
        for (skin_idx, skin) in skins.iter().enumerate() {
            let joints_raw = skin.get("joints").and_then(Value::as_array);
            let joint_indices: Vec<usize> = joints_raw
                .into_iter()
                .flatten()
                .filter_map(|v| v.as_u64().map(|n| n as usize))
                .collect();
            if joint_indices.len() > MAX_SKIN_JOINTS_RUNTIME {
                facts.animation_preflight_issues.push(format!(
                    "skin[{skin_idx}] has {} joints, exceeding runtime skinning limit ({MAX_SKIN_JOINTS_RUNTIME})",
                    joint_indices.len()
                ));
            }
            let joint_set: BTreeSet<usize> = joint_indices.iter().copied().collect();
            let mut joints = Vec::with_capacity(joint_indices.len());
            let mut root_joint = None;
            for &j in &joint_indices {
                if j >= node_count {
                    facts.animation_preflight_issues.push(format!(
                        "skin[{skin_idx}] references out-of-range joint node {j} (node_count={node_count})"
                    ));
                    continue;
                }
                let name = nodes
                    .and_then(|arr| arr.get(j))
                    .and_then(|n| n.get("name"))
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let parent_joint = parent_of[j].filter(|p| joint_set.contains(p));
                if parent_joint.is_none() {
                    root_joint_nodes.insert(j);
                    if root_joint.is_none() {
                        root_joint = name.clone().or_else(|| Some(format!("node_{j}")));
                    }
                }
                joints.push(ProbeJointNode {
                    node_index: j,
                    name,
                    parent_node_index: parent_joint,
                });
            }
            let (rig_convention, matched_humanoid_bones, missing_core_humanoid_bones) =
                gltf::rig(&joints);
            facts.skeletons.push(ProbeSkeletonFacts {
                rig_convention,
                matched_humanoid_bones,
                missing_core_humanoid_bones,
                name: skin.get("name").and_then(Value::as_str).map(str::to_owned),
                joint_count: joint_indices.len(),
                root_joint,
                joints,
            });
        }
    }

    let buffers = gltf::Buffers::read(path, &doc, bin, root_canon.as_deref(), limits);
    gltf::inspect(&doc, &parent_of, &buffers, &mut facts);
    // Bound work across channels, including repeated references to the same accessor.
    let mut motion_budget = 65_536;
    // Inspect animation clips, root motion, and animation.rs hard-fail preflight checks.
    if let Some(animations) = animations {
        for (clip_idx, anim) in animations.iter().enumerate() {
            let name = anim.get("name").and_then(Value::as_str).map(str::to_owned);
            let samplers = anim.get("samplers").and_then(Value::as_array);
            let channels = anim.get("channels").and_then(Value::as_array);
            let sampler_count = samplers.map_or(0, Vec::len);
            let channel_count = channels.map_or(0, Vec::len);
            let mut duration = 0.0f32;
            let mut has_root_motion = false;
            let mut targeted = BTreeSet::new();

            if let Some(samplers) = samplers {
                for (s_idx, sampler) in samplers.iter().enumerate() {
                    let input_idx = sampler
                        .get("input")
                        .and_then(Value::as_u64)
                        .map(|v| v as usize);
                    let output_idx = sampler
                        .get("output")
                        .and_then(Value::as_u64)
                        .map(|v| v as usize);
                    let interp = sampler
                        .get("interpolation")
                        .and_then(Value::as_str)
                        .unwrap_or("LINEAR");
                    if !matches!(interp, "LINEAR" | "STEP" | "CUBICSPLINE") {
                        facts.animation_preflight_issues.push(format!(
                            "animation[{clip_idx}].samplers[{s_idx}] uses unsupported interpolation '{interp}'"
                        ));
                    }
                    let in_acc = input_idx.and_then(|i| accessors.and_then(|a| a.get(i)));
                    let out_acc = output_idx.and_then(|i| accessors.and_then(|a| a.get(i)));
                    let Some(in_acc) = in_acc else {
                        facts.animation_preflight_issues.push(format!(
                            "animation[{clip_idx}].samplers[{s_idx}] references missing input accessor"
                        ));
                        continue;
                    };
                    let Some(out_acc) = out_acc else {
                        facts.animation_preflight_issues.push(format!(
                            "animation[{clip_idx}].samplers[{s_idx}] references missing output accessor"
                        ));
                        continue;
                    };
                    if in_acc.get("type").and_then(Value::as_str) != Some("SCALAR") {
                        facts.animation_preflight_issues.push(format!(
                            "animation[{clip_idx}].samplers[{s_idx}] input accessor is not SCALAR"
                        ));
                    }
                    let in_count = in_acc.get("count").and_then(Value::as_u64).unwrap_or(0);
                    let out_count = out_acc.get("count").and_then(Value::as_u64).unwrap_or(0);
                    if in_count == 0 {
                        facts.animation_preflight_issues.push(format!(
                            "animation[{clip_idx}].samplers[{s_idx}] has zero keyframes"
                        ));
                    }
                    let expected_out = if interp == "CUBICSPLINE" {
                        in_count.saturating_mul(3)
                    } else {
                        in_count
                    };
                    if out_count < expected_out {
                        facts.animation_preflight_issues.push(format!(
                            "animation[{clip_idx}].samplers[{s_idx}] output count ({out_count}) < expected ({expected_out}) for {interp}"
                        ));
                    }
                    if let Some(t) = buffers.end_time(in_acc) {
                        duration = duration.max(t);
                    } else if let Some(max_t) = in_acc
                        .get("max")
                        .and_then(Value::as_array)
                        .and_then(|a| a.first())
                        .and_then(Value::as_f64)
                    {
                        if !(max_t as f32).is_finite() || max_t < 0.0 {
                            facts.animation_preflight_issues.push(format!(
                                "animation[{clip_idx}].samplers[{s_idx}] has invalid max timestamp {max_t}"
                            ));
                        } else {
                            duration = duration.max(max_t as f32);
                        }
                    }
                    if let Some(min_t) = in_acc
                        .get("min")
                        .and_then(Value::as_array)
                        .and_then(|a| a.first())
                        .and_then(Value::as_f64)
                        && (!min_t.is_finite() || min_t < 0.0)
                    {
                        facts.animation_preflight_issues.push(format!(
                            "animation[{clip_idx}].samplers[{s_idx}] has negative or non-finite min timestamp {min_t}"
                        ));
                    }
                }
            }

            if let Some(channels) = channels {
                for (c_idx, channel) in channels.iter().enumerate() {
                    let sampler_idx = channel
                        .get("sampler")
                        .and_then(Value::as_u64)
                        .map(|v| v as usize);
                    if sampler_idx.is_none_or(|i| i >= sampler_count) {
                        facts.animation_preflight_issues.push(format!(
                            "animation[{clip_idx}].channels[{c_idx}] references out-of-range sampler"
                        ));
                    }
                    if let Some(target) = channel.get("target") {
                        let node_idx = target
                            .get("node")
                            .and_then(Value::as_u64)
                            .map(|v| v as usize);
                        let target_path = target.get("path").and_then(Value::as_str).unwrap_or("");
                        if let Some(n) = node_idx {
                            if n >= node_count {
                                facts.animation_preflight_issues.push(format!(
                                    "animation[{clip_idx}].channels[{c_idx}] targets out-of-range node {n}"
                                ));
                            } else {
                                targeted.insert(n);
                                if target_path == "translation" && root_joint_nodes.contains(&n) {
                                    has_root_motion = has_root_motion
                                        || sampler_idx
                                            .and_then(|i| samplers?.get(i))
                                            .and_then(|sampler| {
                                                buffers.moves(sampler, &mut motion_budget)
                                            })
                                            .unwrap_or(true);
                                }
                            }
                        }
                    }
                }
            }

            facts.clips.push(ProbeClipFacts {
                name,
                channel_count,
                sampler_count,
                duration_seconds: duration,
                has_root_motion,
                targeted_nodes: targeted.len(),
            });
        }
    }

    for issue in &facts.animation_preflight_issues {
        report.diagnostics.push(diag(
            "nara.probe.animation_preflight",
            "warning",
            issue.clone(),
            Some(&report.path),
        ));
    }
    report.model = Some(facts);
    report
}

fn is_unsafe_companion_uri(uri: &str) -> bool {
    if uri.is_empty()
        || uri.contains("://")
        || uri.starts_with('/')
        || uri.starts_with('\\')
        || uri.contains(':')
    {
        return true;
    }
    Path::new(uri).components().any(|c| {
        matches!(
            c,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        )
    })
}

fn vec3_from_json(value: Option<&Value>) -> Option<[f32; 3]> {
    let arr = value?.as_array()?;
    if arr.len() < 3 {
        return None;
    }
    let x = arr[0].as_f64()? as f32;
    let y = arr[1].as_f64()? as f32;
    let z = arr[2].as_f64()? as f32;
    (x.is_finite() && y.is_finite() && z.is_finite()).then_some([x, y, z])
}

fn probe_mesh_container(
    path: &Path,
    format: &str,
    limits: &ProbeLimits,
    mut report: ProbeReport,
) -> ProbeReport {
    let mut facts = ProbeModelFacts {
        format: format.into(),
        gltf_version: None,
        scene_count: 1,
        node_count: 1,
        mesh_count: 1,
        primitive_count: 1,
        material_count: 0,
        texture_count: 0,
        skin_count: 0,
        vertex_count: 0,
        index_count: 0,
        triangle_count: 0,
        bounds_min: None,
        bounds_max: None,
        skeletons: Vec::new(),
        clips: Vec::new(),
        material_names: Vec::new(),
        companion_uris: Vec::new(),
        ..Default::default()
    };
    if format == "stl"
        && let Ok(header) = read_prefix(path, 84)
        && header.len() == 84
        && !header.starts_with(b"solid")
    {
        let tris = u64::from(u32::from_le_bytes(header[80..84].try_into().unwrap()));
        facts.triangle_count = tris;
        facts.vertex_count = tris.saturating_mul(3);
        if facts.vertex_count > limits.max_gltf_vertices {
            report.model = Some(facts);
            return fail_limit(
                report,
                ProbeLimitKind::GltfVertices,
                limits.max_gltf_vertices,
                Some(tris.saturating_mul(3)),
                format!(
                    "Binary STL vertex count ({}) exceeds cap ({})",
                    tris.saturating_mul(3),
                    limits.max_gltf_vertices
                ),
            );
        }
    }
    report.model = Some(facts);
    report
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AnimationSource {
    Sprite(&'static str),
    Property(&'static str),
}

fn probe_animation(
    path: &Path,
    limits: &ProbeLimits,
    mut report: ProbeReport,
    source: AnimationSource,
) -> ProbeReport {
    let (label, too_large) = match source {
        AnimationSource::Sprite(_) => ("sprite animation", "Sprite animation metadata exceeds cap"),
        AnimationSource::Property(_) => ("animation asset", "Animation authoring file exceeds cap"),
    };
    let bytes = match read_prefix(path, limits.max_gltf_json_bytes.saturating_add(1)) {
        Ok(b) => b,
        Err(error) => {
            report.status = ProbeStatus::Error;
            report.diagnostics.push(diag(
                "nara.probe.read_error",
                "error",
                format!("Failed to read {label}: {error}"),
                Some(&report.path),
            ));
            return report;
        }
    };
    if bytes.len() > limits.max_gltf_json_bytes {
        return fail_limit(
            report,
            ProbeLimitKind::GltfJsonBytes,
            limits.max_gltf_json_bytes as u64,
            Some(bytes.len() as u64),
            too_large.into(),
        );
    }
    match source {
        AnimationSource::Sprite(format) => probe_sprite_anim(&bytes, format, limits, report),
        AnimationSource::Property(format) => probe_animation_ron(&bytes, format, report),
    }
}

fn probe_sprite_anim(
    bytes: &[u8],
    format: &str,
    limits: &ProbeLimits,
    mut report: ProbeReport,
) -> ProbeReport {
    if format == "aseprite.json" {
        if let Err(depth) = check_json_depth(bytes, limits.max_gltf_json_depth) {
            return fail_limit(
                report,
                ProbeLimitKind::GltfJsonDepth,
                limits.max_gltf_json_depth as u64,
                Some(depth as u64),
                format!("Aseprite JSON nesting depth ({depth}) exceeds cap"),
            );
        }
        let doc: Value = match serde_json::from_slice(bytes) {
            Ok(v) => v,
            Err(error) => {
                report.status = ProbeStatus::InvalidInput;
                report.diagnostics.push(diag(
                    "nara.probe.invalid_aseprite",
                    "error",
                    format!("Malformed Aseprite JSON: {error}"),
                    Some(&report.path),
                ));
                return report;
            }
        };
        let frame_count = match doc.get("frames") {
            Some(Value::Array(arr)) => arr.len(),
            Some(Value::Object(map)) => map.len(),
            _ => 0,
        };
        let tags = doc
            .get("meta")
            .and_then(|m| m.get("frameTags"))
            .and_then(Value::as_array);
        let clip_names: Vec<String> = tags
            .into_iter()
            .flatten()
            .filter_map(|t| t.get("name").and_then(Value::as_str).map(str::to_owned))
            .collect();
        let sheet_image = doc
            .get("meta")
            .and_then(|m| m.get("image"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        report.sprite_animation = Some(ProbeSpriteAnimFacts {
            format: "aseprite.json".into(),
            frame_count,
            tag_count: clip_names.len(),
            clip_names,
            sheet_image,
        });
    } else {
        let text = String::from_utf8_lossy(bytes);
        let frame_count = text
            .matches("duration")
            .count()
            .max(text.matches("rect:").count());
        report.sprite_animation = Some(ProbeSpriteAnimFacts {
            format: "flipbook.ron".into(),
            frame_count,
            tag_count: 0,
            clip_names: Vec::new(),
            sheet_image: None,
        });
    }
    report
}

fn probe_animation_ron(bytes: &[u8], format: &str, mut report: ProbeReport) -> ProbeReport {
    let Ok(text) = std::str::from_utf8(bytes) else {
        report.status = ProbeStatus::InvalidInput;
        report.diagnostics.push(diag(
            "nara.probe.invalid_utf8",
            "error",
            "Animation RON asset is not valid UTF-8",
            Some(&report.path),
        ));
        return report;
    };
    let mut summary = BTreeMap::new();
    summary.insert("lines".into(), text.lines().count());
    if format == "animgraph.ron" {
        summary.insert("states_approx".into(), text.matches("state").count());
        summary.insert(
            "transitions_approx".into(),
            text.matches("transition").count(),
        );
    } else if format == "timeline.ron" {
        summary.insert("tracks_approx".into(), text.matches("track").count());
    } else {
        summary.insert("tracks_approx".into(), text.matches("keyframes").count());
    }
    report.animation = Some(ProbeAnimationFacts {
        format: format.into(),
        summary,
    });
    report
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn worker_requires_success_and_matching_protocol_and_path() {
        #[cfg(unix)]
        use std::os::unix::process::ExitStatusExt;
        #[cfg(windows)]
        use std::os::windows::process::ExitStatusExt;
        use std::process::ExitStatus;

        let request = ProbeRequest {
            protocol_version: PROBE_PROTOCOL_VERSION,
            path: "hero.glb".into(),
            project_root: None,
            limits: ProbeLimits::DEFAULT,
        };
        let finish = |report: &ProbeReport, status| {
            finish_probe(
                &request,
                empty_report(&request.path, "unknown"),
                IsolatedRun {
                    status,
                    stdout: bounded_report_line(report.clone(), request.limits.max_report_bytes)
                        .unwrap(),
                    stderr: vec![],
                    breach: None,
                    peak_memory_bytes: None,
                    cpu_time_ms: None,
                },
            )
        };
        let success = Some(ExitStatus::default());
        let mut report = empty_report(&request.path, "glb");
        assert_eq!(finish(&report, success), report);
        assert_eq!(finish(&report, None).status, ProbeStatus::Error);
        assert_eq!(
            finish(&report, Some(ExitStatus::from_raw(256))).status,
            ProbeStatus::Error
        );
        report.protocol_version += 1;
        assert_eq!(finish(&report, success).status, ProbeStatus::Error);
        report.protocol_version = PROBE_PROTOCOL_VERSION;
        report.path = "other.glb".into();
        let rejected = finish(&report, success);
        assert_eq!(rejected.status, ProbeStatus::Error);
        assert_eq!(rejected.path, request.path);
    }

    #[test]
    fn report_budget_counts_the_final_newline_at_every_level() {
        let mut report = empty_report("hero.glb", "glb");
        report.model = Some(ProbeModelFacts {
            material_names: vec!["material".repeat(8); 128],
            ..Default::default()
        });
        let full = serde_json::to_vec(&report).unwrap().len() + 1;
        let check = |cap| {
            let bytes = bounded_report_line(report.clone(), cap).unwrap();
            assert!(bytes.len() <= cap);
            assert_eq!(bytes.last(), Some(&b'\n'));
            let parsed: ProbeReport = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(parsed.path, report.path);
            (parsed, bytes.len())
        };
        assert_eq!(check(full), (report.clone(), full));
        let (reduced, reduced_len) = check(full - 1);
        assert_eq!(reduced.status, ProbeStatus::ResourceLimit);
        assert_eq!(reduced.model.unwrap().material_names.len(), 32);
        assert_eq!(reduced.limit_breach.unwrap().observed, Some(full as u64));
        assert!(check(reduced_len).0.model.is_some());
        let (minimal, _) = check(reduced_len - 1);
        assert!(minimal.model.is_none());
        assert_eq!(
            minimal.limit_breach.unwrap().kind,
            ProbeLimitKind::ReportBytes
        );
        let (_, minimum) = check(400);
        assert_eq!(check(minimum).1, minimum);
        for cap in [minimum - 1, 1, 0] {
            assert_eq!(
                bounded_report_line(report.clone(), cap).unwrap_err().kind(),
                io::ErrorKind::InvalidInput
            );
        }
    }

    #[test]
    fn probe_capabilities_distinguish_shared_importers_and_external_formats() {
        use ProbeCapability as Probe;
        for (path, expected) in [
            ("hero.VRM", None),
            ("hero.OBJ", Some(Probe::Mesh("obj"))),
            ("hero.GLB", Some(Probe::Gltf { binary: true })),
            ("hero.gltf", Some(Probe::Gltf { binary: false })),
            ("image.KTX2", Some(Probe::Image)),
            ("lib.wgsl", None),
            ("lib.wesl", None),
            ("a.shadergraph.ron", Some(Probe::Graph)),
            ("a.csv", None),
        ] {
            assert_eq!(
                capability(classify_authoring_filename(path)),
                expected,
                "{path}"
            );
            assert_eq!(is_probable_media_path(path), expected.is_some(), "{path}");
        }
    }

    #[test]
    fn animation_probes_accept_the_exact_byte_limit_and_report_the_first_excess_byte() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["walk.flipbook.ron", "walk.anim.ron"] {
            let path = dir.path().join(name);
            let request = ProbeRequest {
                protocol_version: PROBE_PROTOCOL_VERSION,
                path: path.to_string_lossy().into_owned(),
                project_root: Some(dir.path().to_string_lossy().into_owned()),
                limits: ProbeLimits {
                    max_gltf_json_bytes: 2,
                    ..ProbeLimits::DEFAULT
                },
            };
            fs::write(&path, b"()").unwrap();
            assert_eq!(probe_asset_in_process(&request).status, ProbeStatus::Ok);
            fs::write(&path, b"() ").unwrap();
            let report = probe_asset_in_process(&request);
            assert_eq!(report.status, ProbeStatus::ResourceLimit);
            let breach = report.limit_breach.unwrap();
            assert_eq!(breach.kind, ProbeLimitKind::GltfJsonBytes);
            assert_eq!((breach.limit, breach.observed), (2, Some(3)));
        }
    }

    #[test]
    fn png_decompression_bomb_header_is_rejected_before_decode() {
        let dir = tempfile::tempdir().unwrap();
        let bomb = dir.path().join("bomb.png");
        // Valid PNG signature + IHDR claiming 20000x20000 (400M texels) in a 33-byte file.
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"\x89PNG\r\n\x1a\n");
        bytes.extend_from_slice(&13u32.to_be_bytes());
        bytes.extend_from_slice(b"IHDR");
        bytes.extend_from_slice(&20_000u32.to_be_bytes());
        bytes.extend_from_slice(&20_000u32.to_be_bytes());
        bytes.extend_from_slice(&[8, 6, 0, 0, 0]);
        bytes.extend_from_slice(&0u32.to_be_bytes());
        fs::write(&bomb, &bytes).unwrap();

        let report = probe_asset_in_process(&ProbeRequest {
            protocol_version: PROBE_PROTOCOL_VERSION,
            path: bomb.to_string_lossy().into_owned(),
            project_root: Some(dir.path().to_string_lossy().into_owned()),
            limits: ProbeLimits::DEFAULT,
        });
        assert_eq!(report.status, ProbeStatus::ResourceLimit);
        assert_eq!(
            report.limit_breach.as_ref().map(|b| b.kind),
            Some(ProbeLimitKind::ImageDimension)
        );
        let img = report.image.expect("partial header facts preserved");
        assert_eq!(
            (img.width, img.height, img.texels),
            (20_000, 20_000, 400_000_000)
        );
    }

    #[test]
    fn gltf_json_depth_bomb_is_blocked_without_stack_overflow() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("deep.gltf");
        let depth = 128usize;
        let payload = format!("{}{}", "[".repeat(depth), "]".repeat(depth));
        fs::write(&path, payload).unwrap();

        let report = probe_asset_in_process(&ProbeRequest {
            protocol_version: PROBE_PROTOCOL_VERSION,
            path: path.to_string_lossy().into_owned(),
            project_root: Some(dir.path().to_string_lossy().into_owned()),
            limits: ProbeLimits::DEFAULT,
        });
        assert_eq!(report.status, ProbeStatus::ResourceLimit);
        assert_eq!(
            report.limit_breach.as_ref().map(|b| b.kind),
            Some(ProbeLimitKind::GltfJsonDepth)
        );
    }

    #[test]
    fn gltf_rigged_clip_probe_extracts_skeleton_root_motion_and_preflight() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hero.gltf");
        let doc = json!({
            "asset": { "version": "2.0" },
            "scenes": [{ "nodes": [0] }],
            "nodes": [
                { "name": "Hips", "children": [1] },
                { "name": "Spine" }
            ],
            "skins": [{ "name": "HeroRig", "joints": [0, 1] }],
            "accessors": [
                { "type": "SCALAR", "count": 4, "min": [0.0], "max": [1.25] },
                { "type": "VEC3", "count": 4, "min": [-0.5, 0.0, -0.5], "max": [0.5, 1.8, 0.5] },
                { "type": "SCALAR", "count": 0, "min": [-1.0], "max": [1.0] }
            ],
            "meshes": [{
                "primitives": [{ "attributes": { "POSITION": 1 } }]
            }],
            "animations": [{
                "name": "Walk",
                "samplers": [
                    { "input": 0, "output": 1, "interpolation": "LINEAR" },
                    { "input": 2, "output": 1, "interpolation": "CUBICSPLINE" }
                ],
                "channels": [
                    { "sampler": 0, "target": { "node": 0, "path": "translation" } },
                    { "sampler": 1, "target": { "node": 99, "path": "rotation" } }
                ]
            }]
        });
        fs::write(&path, serde_json::to_vec(&doc).unwrap()).unwrap();

        let report = probe_asset_in_process(&ProbeRequest {
            protocol_version: PROBE_PROTOCOL_VERSION,
            path: path.to_string_lossy().into_owned(),
            project_root: Some(dir.path().to_string_lossy().into_owned()),
            limits: ProbeLimits::DEFAULT,
        });
        assert_eq!(report.status, ProbeStatus::Ok);
        let model = report.model.expect("model facts");
        assert_eq!(model.skeletons.len(), 1);
        assert_eq!(model.skeletons[0].root_joint.as_deref(), Some("Hips"));
        assert_eq!(model.clips.len(), 1);
        assert!(model.clips[0].has_root_motion);
        assert!((model.clips[0].duration_seconds - 1.25).abs() < 1e-4);
        assert!(
            model.animation_preflight_issues.len() >= 2,
            "expected preflight catches for zero keyframes / negative min / out-of-range node: {:?}",
            model.animation_preflight_issues
        );
    }

    #[test]
    fn empty_scene_excludes_unreferenced_meshes_and_explicit_root_must_exist() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("empty.gltf");
        let mut doc = json!({"asset":{"version":"2.0"},
            "meshes":[{"primitives":[{"attributes":{"POSITION":0}}]}],
            "accessors":[{"type":"VEC3","componentType":5126,"count":3,"min":[0,0,0],"max":[1,1,1]}]});
        let mut request = ProbeRequest {
            protocol_version: PROBE_PROTOCOL_VERSION,
            path: path.to_str().unwrap().into(),
            project_root: None,
            limits: Default::default(),
        };
        fs::write(&path, doc.to_string()).unwrap();
        assert!(
            probe_asset_in_process(&request)
                .model
                .unwrap()
                .rest_bounds
                .is_some()
        );
        doc["scenes"] = json!([{"nodes":[]}]);
        fs::write(&path, doc.to_string()).unwrap();
        assert!(
            probe_asset_in_process(&request)
                .model
                .unwrap()
                .rest_bounds
                .is_none()
        );
        doc["nodes"] = json!([{}]);
        doc["scenes"] = json!([{"nodes":[0]}]);
        fs::write(&path, doc.to_string()).unwrap();
        assert!(
            probe_asset_in_process(&request)
                .model
                .unwrap()
                .rest_bounds
                .is_none()
        );
        for root in [dir.path().join("missing"), path] {
            request.project_root = Some(root.to_str().unwrap().into());
            let report = probe_asset_in_process(&request);
            assert_eq!(report.status, ProbeStatus::InvalidInput);
            assert_eq!(
                report.diagnostics[0].code,
                "nara.probe.invalid_project_root"
            );
        }
    }

    #[test]
    fn rejects_inconsistent_glb_headers_chunks_and_padding() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("invalid.glb");
        let request = ProbeRequest {
            protocol_version: PROBE_PROTOCOL_VERSION,
            path: path.to_str().unwrap().into(),
            project_root: None,
            limits: Default::default(),
        };
        let mut doc = json!({"asset":{"version":"2.0"},"buffers":[{"byteLength":1}]})
            .to_string()
            .into_bytes();
        doc.resize(doc.len().next_multiple_of(4), b' ');
        let chunk = 20 + doc.len();
        let total = (chunk + 12) as u32;
        let mut valid = b"glTF".to_vec();
        valid.extend(2u32.to_le_bytes());
        valid.extend(total.to_le_bytes());
        valid.extend((doc.len() as u32).to_le_bytes());
        valid.extend(b"JSON");
        valid.extend(&doc);
        valid.extend(4u32.to_le_bytes());
        valid.extend(b"BIN\0\x01\0\0\0");
        fs::write(&path, &valid).unwrap();
        assert_eq!(probe_asset_in_process(&request).status, ProbeStatus::Ok);
        let reject = |bytes: &[u8]| {
            fs::write(&path, bytes).unwrap();
            let report = probe_asset_in_process(&request);
            assert_eq!(report.status, ProbeStatus::InvalidInput);
            assert_eq!(report.diagnostics[0].code, "nara.probe.invalid_glb");
        };
        for (at, n) in [
            (8, total + 4),
            (8, total - 4),
            (12, doc.len() as u32 - 1),
            (12, u32::MAX - 3),
            (chunk, 8),
            (chunk, 3),
            (chunk, 0),
            (chunk + 8, 257),
        ] {
            let mut bytes = valid.clone();
            bytes[at..at + 4].copy_from_slice(&n.to_le_bytes());
            reject(&bytes);
        }
        for end in [chunk, chunk + 4, chunk + 8] {
            let mut bytes = valid[..end].to_vec();
            bytes[8..12].copy_from_slice(&(end as u32).to_le_bytes());
            reject(&bytes);
        }
    }

    #[test]
    fn glb_samples_interleaved_geometry_rig_and_animation_without_sidecars() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hero.glb");
        let doc = json!({
            "asset":{"version":"2.0"},"scenes":[{"nodes":[0]}],"scene":0,
            "nodes":[{"name":"mixamorig:Hips","children":[1],"translation":[2,3,4]},
            {"name":"mixamorig:Spine","mesh":0,"rotation":[0,0,1,0]}],
            "skins":[{"joints":[0,1]}],"buffers":[{"byteLength":100}],
            "bufferViews":[{"buffer":0,"byteLength":60,"byteStride":20},
                {"buffer":0,"byteOffset":60,"byteLength":6},
                {"buffer":0,"byteOffset":68,"byteLength":8},
                {"buffer":0,"byteOffset":76,"byteLength":24}],
            "accessors":[
                {"bufferView":0,"type":"VEC3","componentType":5126,"count":3,"min":[0,0,0],"max":[1,4,0]},
                {"bufferView":0,"byteOffset":12,"type":"VEC2","componentType":5126,"count":3},
                {"bufferView":1,"type":"SCALAR","componentType":5123,"count":3},
                {"bufferView":2,"type":"SCALAR","componentType":5126,"count":2},
                {"bufferView":3,"type":"VEC3","componentType":5126,"count":2}],
            "meshes":[{"primitives":[{"attributes":{"POSITION":0,"TEXCOORD_0":1},"indices":2},
                {"attributes":{"POSITION":0}}]}],
            "animations":[{"name":"walk","channels":[{"sampler":0,"target":{"node":0,"path":"translation"}}],
                "samplers":[{"input":3,"output":4}]}]
        });
        let mut header = serde_json::to_vec(&doc).unwrap();
        header.resize(header.len().next_multiple_of(4), b' ');
        let mut bin = Vec::new();
        for v in [
            0f32, 0., 0., 0., 0., 1., 0., 0., 0.5, 0., 0., 4., 0., 1., 0.,
        ] {
            bin.extend(v.to_le_bytes());
        }
        bin.extend([0, 0, 1, 0, 2, 0, 0, 0]);
        for v in [0f32, 1.25, 0., 0., 0., 1., 0., 0.] {
            bin.extend(v.to_le_bytes());
        }
        let mut bytes = b"glTF".to_vec();
        bytes.extend(2u32.to_le_bytes());
        bytes.extend(((28 + header.len() + bin.len()) as u32).to_le_bytes());
        bytes.extend((header.len() as u32).to_le_bytes());
        bytes.extend(b"JSON");
        bytes.extend(header);
        bytes.extend((bin.len() as u32).to_le_bytes());
        bytes.extend(b"BIN\0");
        bytes.extend(bin);
        fs::write(&path, &bytes).unwrap();
        let request = ProbeRequest {
            protocol_version: PROBE_PROTOCOL_VERSION,
            path: path.to_str().unwrap().to_owned(),
            project_root: Some(dir.path().to_str().unwrap().to_owned()),
            limits: Default::default(),
        };
        let report = probe_asset_in_process(&request);
        assert_eq!(report.status, ProbeStatus::Ok);
        let m = report.model.as_ref().unwrap();
        assert_eq!(m.rest_bounds, Some([[1., -1., 4.], [2., 3., 4.]]));
        assert_eq!(m.lod0_triangles, 2);
        assert_eq!(m.missing_base_color_textures, 2);
        assert_eq!(m.duplicate_geometry_groups, 1);
        assert_eq!(m.degenerate_uv_triangles, 1);
        assert_eq!(m.missing_texcoord_primitives, 1);
        assert_eq!(m.unchecked_primitives, 0);
        let rig = &m.skeletons[0];
        assert_eq!(rig.rig_convention.as_deref(), Some("mixamo"));
        assert_eq!(rig.matched_humanoid_bones, ["Hips", "Spine"]);
        assert!(rig.missing_core_humanoid_bones.iter().any(|b| b == "Head"));
        assert_eq!(m.clips[0].duration_seconds, 1.25);
        assert!(m.clips[0].has_root_motion);
        let fit = m.recommended_placement.as_ref().unwrap();
        assert_eq!(fit.uniform_scale, 0.45);
        assert_eq!(fit.fitted_min[1], 0.);
        let plan = build_asset_plan(&report, None);
        assert_eq!(plan["placement"], json!(fit));
        let wire = serde_json::to_value(&report).unwrap();
        let clip = &wire["model"]["clips"][0];
        assert_eq!(clip["duration_seconds"], 1.25);
        assert!(clip.get("duration_secs").is_none());
        assert_eq!(serde_json::from_value::<ProbeReport>(wire).unwrap(), report);
        let mut limited = request.clone();
        limited.limits.max_decoded_buffer_bytes = 99;
        assert_eq!(
            probe_asset_in_process(&limited).status,
            ProbeStatus::ResourceLimit
        );
        assert_eq!(fs::read(&path).unwrap(), bytes);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn gltf_only_inspects_bounded_companions_and_never_fits_cyclic_nodes() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("assets");
        fs::create_dir(&root).unwrap();
        let path = root.join("mesh.gltf");
        fs::write(root.join("mesh.bin"), [0; 36]).unwrap();
        fs::write(dir.path().join("outside.bin"), [0; 36]).unwrap();
        let request = ProbeRequest {
            protocol_version: PROBE_PROTOCOL_VERSION,
            path: path.to_string_lossy().into_owned(),
            project_root: Some(root.to_string_lossy().into_owned()),
            limits: ProbeLimits::DEFAULT,
        };
        let mut doc = json!({
            "asset": {"version": "2.0"}, "scenes": [{"nodes": [0]}],
            "nodes": [{"mesh": 0}], "meshes": [{"primitives": [{"attributes": {"POSITION": 0}}]}],
            "accessors": [{"bufferView": 0, "componentType": 5126, "type": "VEC3", "count": 3,
                "min": [0,0,0], "max": [0,0,0]}],
            "bufferViews": [{"buffer": 0, "byteLength": 36}],
            "buffers": [{"byteLength": 36}]
        });
        let inspect = |doc: &Value| {
            fs::write(&path, doc.to_string()).unwrap();
            probe_asset_in_process(&request).model.unwrap()
        };
        for (uri, unchecked) in [
            ("mesh.bin", 0),
            (
                "data:application/octet-stream;base64,AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
                0,
            ),
            ("../outside.bin", 1),
        ] {
            doc["buffers"][0]["uri"] = json!(uri);
            let model = inspect(&doc);
            assert_eq!(model.unchecked_primitives, unchecked);
            assert_eq!(model.recommended_placement.unwrap().uniform_scale, 1.);
            assert!(gltf::placement(model.rest_bounds.unwrap(), Some(1.8)).is_none());
        }
        doc["nodes"][0]["children"] = json!([0]);
        assert!(inspect(&doc).rest_bounds.is_none());
    }

    #[test]
    fn gltf_vertex_limit_and_exact_boundary_behave_honestly() {
        let dir = tempfile::tempdir().unwrap();
        let make = |name: &str, verts: u64| {
            let p = dir.path().join(name);
            let doc = json!({
                "asset": { "version": "2.0" },
                "accessors": [{ "type": "VEC3", "count": verts }],
                "meshes": [{ "primitives": [{ "attributes": { "POSITION": 0 } }] }]
            });
            fs::write(&p, serde_json::to_vec(&doc).unwrap()).unwrap();
            p
        };
        let ok_path = make("boundary.gltf", ProbeLimits::DEFAULT.max_gltf_vertices);
        let ok_report = probe_asset_in_process(&ProbeRequest {
            protocol_version: PROBE_PROTOCOL_VERSION,
            path: ok_path.to_string_lossy().into_owned(),
            project_root: Some(dir.path().to_string_lossy().into_owned()),
            limits: ProbeLimits::DEFAULT,
        });
        assert_eq!(ok_report.status, ProbeStatus::Ok);

        let bomb_path = make("over.gltf", ProbeLimits::DEFAULT.max_gltf_vertices + 1);
        let bomb_report = probe_asset_in_process(&ProbeRequest {
            protocol_version: PROBE_PROTOCOL_VERSION,
            path: bomb_path.to_string_lossy().into_owned(),
            project_root: Some(dir.path().to_string_lossy().into_owned()),
            limits: ProbeLimits::DEFAULT,
        });
        assert_eq!(bomb_report.status, ProbeStatus::ResourceLimit);
        assert_eq!(
            bomb_report.limit_breach.as_ref().map(|b| b.kind),
            Some(ProbeLimitKind::GltfVertices)
        );
    }

    #[test]
    fn probes_radiance_hdr_and_openexr_headers_and_catches_dimension_bombs() {
        let dir = tempfile::tempdir().unwrap();
        assert!(is_probable_media_path("sky.hdr"));
        assert!(is_probable_media_path("studio.exr"));

        let hdr_path = dir.path().join("sky.hdr");
        fs::write(
            &hdr_path,
            b"#?RADIANCE\nFORMAT=32-bit_rle_rgbe\n\n-Y 512 +X 1024\n",
        )
        .unwrap();
        let hdr_report = probe_asset_in_process(&ProbeRequest {
            protocol_version: PROBE_PROTOCOL_VERSION,
            path: hdr_path.to_string_lossy().into_owned(),
            project_root: Some(dir.path().to_string_lossy().into_owned()),
            limits: ProbeLimits::DEFAULT,
        });
        assert_eq!(hdr_report.status, ProbeStatus::Ok);
        assert_eq!(hdr_report.detected_kind, "nara.hdr-image");
        let hdr_facts = hdr_report.image.unwrap();
        assert_eq!(hdr_facts.format, "hdr");
        assert_eq!((hdr_facts.width, hdr_facts.height), (1024, 512));

        let mut exr = vec![0x76, 0x2F, 0x31, 0x01];
        exr.extend_from_slice(&2u32.to_le_bytes());
        exr.extend_from_slice(b"displayWindow\0box2i\0");
        exr.extend_from_slice(&16i32.to_le_bytes());
        for v in [0i32, 0, 511, 255] {
            exr.extend_from_slice(&v.to_le_bytes());
        }
        exr.extend_from_slice(b"dataWindow\0box2i\0");
        exr.extend_from_slice(&16i32.to_le_bytes());
        for v in [0i32, 0, 511, 255] {
            exr.extend_from_slice(&v.to_le_bytes());
        }
        exr.push(0);
        let exr_path = dir.path().join("studio.exr");
        fs::write(&exr_path, &exr).unwrap();
        let exr_report = probe_asset_in_process(&ProbeRequest {
            protocol_version: PROBE_PROTOCOL_VERSION,
            path: exr_path.to_string_lossy().into_owned(),
            project_root: Some(dir.path().to_string_lossy().into_owned()),
            limits: ProbeLimits::DEFAULT,
        });
        assert_eq!(exr_report.status, ProbeStatus::Ok);
        assert_eq!(exr_report.detected_kind, "nara.hdr-image");
        let exr_facts = exr_report.image.unwrap();
        assert_eq!(exr_facts.format, "exr");
        assert_eq!((exr_facts.width, exr_facts.height), (512, 256));

        // Oversized dataWindow EXR triggers ResourceLimit.
        let mut exr_bomb = vec![0x76, 0x2F, 0x31, 0x01];
        exr_bomb.extend_from_slice(&2u32.to_le_bytes());
        exr_bomb.extend_from_slice(b"displayWindow\0box2i\0");
        exr_bomb.extend_from_slice(&16i32.to_le_bytes());
        for v in [0i32, 0, 7, 3] {
            exr_bomb.extend_from_slice(&v.to_le_bytes());
        }
        exr_bomb.extend_from_slice(b"dataWindow\0box2i\0");
        exr_bomb.extend_from_slice(&16i32.to_le_bytes());
        for v in [0i32, 0, 20_000, 10_000] {
            exr_bomb.extend_from_slice(&v.to_le_bytes());
        }
        exr_bomb.push(0);
        let bomb_path = dir.path().join("bomb.exr");
        fs::write(&bomb_path, &exr_bomb).unwrap();
        let bomb_report = probe_asset_in_process(&ProbeRequest {
            protocol_version: PROBE_PROTOCOL_VERSION,
            path: bomb_path.to_string_lossy().into_owned(),
            project_root: Some(dir.path().to_string_lossy().into_owned()),
            limits: ProbeLimits::DEFAULT,
        });
        assert_eq!(bomb_report.status, ProbeStatus::ResourceLimit);
        assert_eq!(
            bomb_report.limit_breach.as_ref().map(|b| b.kind),
            Some(ProbeLimitKind::ImageDimension)
        );
    }

    #[test]
    fn canonical_verbatim_root_resolves_nested_targets_and_gltf_companions() {
        let dir = tempfile::tempdir().unwrap();
        let models = dir.path().join("assets").join("models");
        let textures = models.join("textures");
        let buffers = models.join("buffers");
        fs::create_dir_all(&textures).unwrap();
        fs::create_dir_all(&buffers).unwrap();

        // Write a tiny valid 1x1 PNG companion and a 3-vertex binary buffer (36 bytes)
        // plus a 2-keyframe translation animation buffer (24 + 8 = 32 bytes) so Buffers::read
        // exercises external nested URI loading under a CanonicalPath verbatim root.
        let mut buffer_bytes = Vec::new();
        for pos in [[0.0f32, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]] {
            for c in pos {
                buffer_bytes.extend_from_slice(&c.to_le_bytes());
            }
        }
        for t in [0.0f32, 1.0] {
            buffer_bytes.extend_from_slice(&t.to_le_bytes());
        }
        for tr in [[0.0f32, 0.0, 0.0], [0.0, 2.0, 0.0]] {
            for c in tr {
                buffer_bytes.extend_from_slice(&c.to_le_bytes());
            }
        }
        let bin_path = buffers.join("mesh.bin");
        fs::write(&bin_path, &buffer_bytes).unwrap();
        let tex_path = textures.join("albedo.png");
        let png_bytes = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        fs::write(&tex_path, &png_bytes).unwrap();

        let gltf_json = json!({
            "asset": { "version": "2.0" },
            "buffers": [{ "uri": "buffers/mesh.bin", "byteLength": buffer_bytes.len() }],
            "bufferViews": [
                { "buffer": 0, "byteOffset": 0, "byteLength": 36 },
                { "buffer": 0, "byteOffset": 36, "byteLength": 8 },
                { "buffer": 0, "byteOffset": 44, "byteLength": 24 }
            ],
            "accessors": [
                {
                    "bufferView": 0,
                    "componentType": 5126,
                    "count": 3,
                    "type": "VEC3",
                    "min": [0.0, 0.0, 0.0],
                    "max": [1.0, 1.0, 0.0]
                },
                {
                    "bufferView": 1,
                    "componentType": 5126,
                    "count": 2,
                    "type": "SCALAR",
                    "min": [0.0],
                    "max": [1.0]
                },
                {
                    "bufferView": 2,
                    "componentType": 5126,
                    "count": 2,
                    "type": "VEC3"
                }
            ],
            "images": [{ "uri": "textures/albedo.png" }],
            "meshes": [{ "primitives": [{ "attributes": { "POSITION": 0 } }] }],
            "nodes": [{ "name": "Root", "mesh": 0 }],
            "skins": [{ "joints": [0] }],
            "animations": [{
                "name": "Move",
                "samplers": [{ "input": 1, "output": 2 }],
                "channels": [{ "sampler": 0, "target": { "node": 0, "path": "translation" } }]
            }]
        });
        let gltf_path = models.join("hero.gltf");
        fs::write(&gltf_path, serde_json::to_vec(&gltf_json).unwrap()).unwrap();
        let glb_path = models.join("hero.glb");
        fs::write(&glb_path, b"glTF").unwrap();

        let canonical_root = CanonicalPath::resolve_existing(dir.path()).unwrap();
        let resolved_glb =
            resolve_probe_target(canonical_root.as_path(), "models/hero.glb", Some("assets"));
        assert!(
            CanonicalPath::resolve_existing(&resolved_glb)
                .unwrap()
                .same_as(&CanonicalPath::resolve_existing(&glb_path).unwrap())
        );

        let resolved_gltf =
            resolve_probe_target(canonical_root.as_path(), "models/hero.gltf", Some("assets"));
        let canonical_gltf = CanonicalPath::resolve_existing(&resolved_gltf).unwrap();
        let report = probe_asset_in_process(&ProbeRequest {
            protocol_version: PROBE_PROTOCOL_VERSION,
            path: canonical_gltf.as_path().to_string_lossy().into_owned(),
            project_root: Some(canonical_root.as_path().to_string_lossy().into_owned()),
            limits: ProbeLimits::DEFAULT,
        });
        assert_eq!(report.status, ProbeStatus::Ok, "{:?}", report.diagnostics);
        assert!(
            report
                .diagnostics
                .iter()
                .all(|d| d.code != "nara.probe.unsafe_companion_uri"),
            "{:?}",
            report.diagnostics
        );
        // Main .gltf + buffers/mesh.bin + textures/albedo.png = 3 files in closure.
        assert_eq!(report.closure_files, 3);
        let model = report.model.expect("model facts");
        assert_eq!(model.vertex_count, 3);
        assert_eq!(model.clips.len(), 1);
        assert!((model.clips[0].duration_seconds - 1.0).abs() < 1e-4);
        assert!(model.clips[0].has_root_motion);

        // Relative request.path against a verbatim project_root must also succeed.
        let relative_report = probe_asset_in_process(&ProbeRequest {
            protocol_version: PROBE_PROTOCOL_VERSION,
            path: "assets/models/hero.gltf".into(),
            project_root: Some(canonical_root.as_path().to_string_lossy().into_owned()),
            limits: ProbeLimits::DEFAULT,
        });
        assert_eq!(
            relative_report.status,
            ProbeStatus::Ok,
            "{:?}",
            relative_report.diagnostics
        );
        assert_eq!(relative_report.closure_files, 3);
    }
}
