//! Isolated untrusted asset probe worker & parent supervisor (ADR-011 §4).
//!
//! Performs layered header-first inspection of `.glb`/`.gltf`, `.flipbook.ron`, `.aseprite.json`,
//! `.animgraph.ron`, `.anim.ron`, `.timeline.ron`, images (`.png`/`.ktx2`/`.jpg`/`.webp`/`.hdr`/`.exr`),
//! and audio (`.wav`/`.ogg`/`.opus`) inside a short-lived read-only worker subprocess bounded by OS
//! Job Object / `setrlimit` caps (`512 MiB` RAM, `3s` CPU, `5s` wallclock, `64 MiB` main file,
//! `128 MiB` closure, `1 MiB` report).

use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::{self, Read},
    path::{Component, Path, PathBuf},
};

use nara_asset_core::{SuffixClassification, classify_authoring_filename};
use nara_core::{fs::CanonicalPath, vfs::join_native_path};
pub use nara_dev_protocol::probe::{
    PROBE_PROTOCOL_VERSION, ProbeAnimationFacts, ProbeAudioFacts, ProbeClipFacts, ProbeDiagnostic,
    ProbeImageFacts, ProbeJointNode, ProbeLimitBreach, ProbeLimitKind, ProbeLimits,
    ProbeModelFacts, ProbePlacementPlan, ProbeReport, ProbeRequest, ProbeSkeletonFacts,
    ProbeSpriteAnimFacts, ProbeStatus,
};
use serde_json::{Value, json};

mod animation;
mod audio;
mod gltf;
mod image;
mod mesh;
mod model;
mod plan;
mod report;
mod target;
#[cfg(test)]
mod tests;
mod worker;

use animation::{AnimationSource, probe_animation};
use audio::probe_audio;
use image::probe_image;
use mesh::probe_mesh_container;
use model::{is_unsafe_companion_uri, probe_gltf_or_glb, vec3_from_json};
use report::*;
use target::{
    ProbeCapability, capability, detect_kind, normalize_joined_path, project_root,
    resolve_target_path,
};

pub use plan::build_asset_plan;
pub use target::{is_probable_media_path, resolve_probe_target};
pub use worker::{
    PROBE_WORKER_SUBCOMMAND, execute_probe_worker_stdio, resolve_probe_worker_executable,
    run_isolated_probe,
};

// Callers may lower protocol budgets, but cannot lift the worker safety ceilings.
fn valid_limits(limits: &ProbeLimits) -> bool {
    let cap = ProbeLimits::DEFAULT;
    limits.max_main_file_bytes <= cap.max_main_file_bytes
        && limits.max_closure_bytes <= cap.max_closure_bytes
        && limits.max_closure_files <= cap.max_closure_files
        && limits.max_gltf_json_bytes <= cap.max_gltf_json_bytes
        && limits.max_gltf_json_depth <= cap.max_gltf_json_depth
        && limits.max_gltf_nodes <= cap.max_gltf_nodes
        && limits.max_gltf_primitives <= cap.max_gltf_primitives
        && limits.max_gltf_vertices <= cap.max_gltf_vertices
        && limits.max_gltf_indices <= cap.max_gltf_indices
        && limits.max_image_bytes <= cap.max_image_bytes
        && limits.max_image_dimension <= cap.max_image_dimension
        && limits.max_image_texels <= cap.max_image_texels
        && limits.max_decoded_buffer_bytes <= cap.max_decoded_buffer_bytes
        && limits.max_worker_ram_bytes <= cap.max_worker_ram_bytes
        && limits.worker_cpu_secs <= cap.worker_cpu_secs
        && (1..=cap.worker_wall_secs).contains(&limits.worker_wall_secs)
        && limits.max_report_bytes <= cap.max_report_bytes
}

fn closure_breach(
    report: &ProbeReport,
    limits: &ProbeLimits,
) -> Option<(ProbeLimitKind, u64, u64)> {
    if report.closure_files > limits.max_closure_files {
        Some((
            ProbeLimitKind::ClosureFiles,
            limits.max_closure_files as u64,
            report.closure_files as u64,
        ))
    } else if report.closure_bytes > limits.max_closure_bytes {
        Some((
            ProbeLimitKind::ClosureBytes,
            limits.max_closure_bytes,
            report.closure_bytes,
        ))
    } else {
        None
    }
}

fn invalid_limits(path: &str) -> ProbeReport {
    let mut report = empty_report(path, "unknown");
    failure(
        &mut report,
        ProbeStatus::InvalidInput,
        "nara.probe.invalid_request",
        "Probe limits are outside the protocol bounds",
    );
    report
}

/// Layered header-first untrusted asset probe (safe to call in-process for tests or inside worker).
pub fn probe_asset_in_process(request: &ProbeRequest) -> ProbeReport {
    if !valid_limits(&request.limits) {
        return invalid_limits(&request.path);
    }
    let target = resolve_target_path(request);
    let classification = classify_authoring_filename(&request.path);
    let handler = capability(classification);
    let kind = detect_kind(&request.path, classification);
    let mut report = empty_report(&request.path, &kind);

    if request.protocol_version != PROBE_PROTOCOL_VERSION {
        failure(
            &mut report,
            ProbeStatus::InvalidInput,
            "nara.probe.protocol_mismatch",
            format!(
                "Unsupported probe protocol version {} (expected {PROBE_PROTOCOL_VERSION})",
                request.protocol_version
            ),
        );
        return report;
    }

    // Refuse symlink escapes outside project_root when project_root is provided.
    let Ok(root) = project_root(request) else {
        return invalid_root(report);
    };
    if let Some(root) = &root
        && !CanonicalPath::resolve_existing(&target).is_ok_and(|path| root.contains(&path))
    {
        failure(
            &mut report,
            ProbeStatus::InvalidInput,
            "nara.probe.path_outside_root",
            "Target asset path escapes the declared project root",
        );
        return report;
    }

    let meta = match fs::metadata(&target) {
        Ok(meta) if meta.is_file() => meta,
        Ok(_) => {
            failure(
                &mut report,
                ProbeStatus::InvalidInput,
                "nara.probe.not_a_file",
                "Target path is not a regular file",
            );
            return report;
        }
        Err(error) => {
            failure(
                &mut report,
                ProbeStatus::Error,
                "nara.probe.read_error",
                format!("Could not stat asset: {error}"),
            );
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

    if let Some((kind, limit, observed)) = closure_breach(&report, &request.limits) {
        return fail_limit(
            report,
            kind,
            limit,
            Some(observed),
            "Main file exceeds asset closure budget".into(),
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
                failure(
                    &mut report,
                    ProbeStatus::Error,
                    "nara.graph.read",
                    e.to_string(),
                );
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

fn read_prefix(path: &Path, cap: usize) -> io::Result<Vec<u8>> {
    let file = File::open(path)?;
    let mut buf = Vec::with_capacity(cap.min(64 * 1024));
    file.take(cap as u64).read_to_end(&mut buf)?;
    Ok(buf)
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
