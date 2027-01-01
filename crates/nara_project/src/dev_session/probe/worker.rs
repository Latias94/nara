use super::*;
use crate::bounded_json::BoundedJson;

use nara_cook::process::{IsolatedBreach, IsolatedRun, ProcessLimits, exchange_isolated};
use std::{env, ffi::OsString, io::Write, time::Duration};
const MAX_REQUEST_BYTES: usize = 256 * 1024;
const MAX_STDERR_BYTES: usize = 64 * 1024;

/// Hidden internal subcommand accepted by the `nara` CLI binary to act as the isolated probe worker.
pub const PROBE_WORKER_SUBCOMMAND: &str = "__probe-worker";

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

fn process_limits(limits: ProbeLimits) -> ProcessLimits {
    ProcessLimits {
        memory_bytes: Some(limits.max_worker_ram_bytes),
        cpu_time_secs: Some(limits.worker_cpu_secs),
        wall_time: Duration::from_secs(limits.worker_wall_secs),
        max_active_processes: Some(1),
        read_only_fs: true,
        max_stdout_bytes: limits.max_report_bytes,
        max_stderr_bytes: MAX_STDERR_BYTES,
    }
}

/// Executes an untrusted asset probe inside a parent-enforced isolated subprocess.
pub fn run_isolated_probe(
    worker_exe: &Path,
    worker_args: &[OsString],
    request: &ProbeRequest,
    stop: impl FnMut() -> bool,
) -> ProbeReport {
    if !valid_limits(&request.limits) {
        return invalid_limits(&request.path);
    }
    let mut partial = empty_report(&request.path, "unknown");
    let Ok(root) = project_root(request) else {
        return invalid_root(partial);
    };
    let target_path = resolve_target_path(request);
    let metadata = match &root {
        None => fs::metadata(&target_path).ok(),
        Some(root) => CanonicalPath::resolve_existing(&target_path)
            .ok()
            .filter(|path| root.contains(path))
            .and_then(|path| fs::symlink_metadata(path.as_path()).ok()),
    };
    if let Some(meta) = metadata.filter(fs::Metadata::is_file) {
        partial.file_bytes = meta.len();
    }
    // Resolve the root in the caller's cwd. Keep the original path on the wire
    // for response correlation and preserve rootless companion confinement.
    let mut wire = request.clone();
    if let Some(root) = &root {
        let Some(absolute) = root.as_path().to_str() else {
            return invalid_root(partial);
        };
        wire.project_root = Some(absolute.to_owned());
    }
    let Ok(payload) = BoundedJson::line(&wire, MAX_REQUEST_BYTES) else {
        failure(
            &mut partial,
            ProbeStatus::InvalidInput,
            "nara.probe.invalid_request",
            "Failed to encode probe request",
        );
        return partial;
    };
    if !payload.fits() {
        failure(
            &mut partial,
            ProbeStatus::InvalidInput,
            "nara.probe.invalid_request",
            "Probe request exceeded maximum input bytes",
        );
        return partial;
    }
    // The supervisor owns both pipes and the process group/job until reaped, including
    // on cancellation, timeout, output overflow and early I/O errors.
    let limits = process_limits(request.limits);

    let work_dir = match root {
        Some(root) => root.into_path_buf(),
        None if target_path.is_relative() => match env::current_dir() {
            Ok(cwd) => cwd,
            Err(_) => return invalid_root(partial),
        },
        None => target_path
            .parent()
            .filter(|p| p.is_dir())
            .map(Path::to_path_buf)
            .unwrap_or_else(env::temp_dir),
    };
    let run = match exchange_isolated(
        &work_dir,
        worker_exe,
        worker_args,
        &[],
        &payload.bytes,
        &limits,
        stop,
    ) {
        Ok(run) => run,
        Err(error) => {
            failure(
                &mut partial,
                ProbeStatus::Error,
                "nara.probe.worker_failed",
                format!("Failed to launch isolated probe worker: {error}"),
            );
            return partial;
        }
    };

    finish_probe(request, partial, run)
}

pub(super) fn finish_probe(
    request: &ProbeRequest,
    mut partial: ProbeReport,
    run: IsolatedRun,
) -> ProbeReport {
    if let Some(breach) = run.breach {
        return report_parent_breach(
            partial,
            &request.limits,
            breach,
            run.peak_memory_bytes,
            run.cpu_time_ms,
        );
    }
    let message = if !run.status.is_some_and(|status| status.success()) {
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
    failure(
        &mut partial,
        ProbeStatus::Error,
        "nara.probe.worker_failed",
        message,
    );
    partial
}

fn report_parent_breach(
    mut partial: ProbeReport,
    limits: &ProbeLimits,
    breach: IsolatedBreach,
    peak_memory_bytes: Option<u64>,
    cpu_time_ms: Option<u64>,
) -> ProbeReport {
    let (kind, limit, observed, detail) = match breach {
        IsolatedBreach::Memory => (
            ProbeLimitKind::WorkerMemory,
            limits.max_worker_ram_bytes,
            peak_memory_bytes,
            format!(
                "Isolated probe worker exceeded memory cap ({} MiB)",
                limits.max_worker_ram_bytes / (1024 * 1024)
            ),
        ),
        IsolatedBreach::CpuTime => (
            ProbeLimitKind::WorkerCpuTime,
            limits.worker_cpu_secs,
            cpu_time_ms.map(|ms| ms / 1000),
            format!(
                "Isolated probe worker exceeded CPU time cap ({}s)",
                limits.worker_cpu_secs
            ),
        ),
        IsolatedBreach::WallTime => (
            ProbeLimitKind::WorkerWallTime,
            limits.worker_wall_secs,
            Some(limits.worker_wall_secs),
            format!(
                "Isolated probe worker exceeded wallclock cap ({}s)",
                limits.worker_wall_secs
            ),
        ),
        IsolatedBreach::OutputCap => (
            ProbeLimitKind::ReportBytes,
            limits.max_report_bytes as u64,
            Some(limits.max_report_bytes as u64),
            format!(
                "Isolated probe worker report exceeded {} bytes",
                limits.max_report_bytes
            ),
        ),
        IsolatedBreach::Cancelled => {
            failure(
                &mut partial,
                ProbeStatus::Error,
                "nara.probe.cancelled",
                "Isolated probe was cancelled",
            );
            return partial;
        }
    };
    fail_limit(partial, kind, limit, observed, detail)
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
    write_report_bounded(
        report,
        request
            .limits
            .max_report_bytes
            .min(ProbeLimits::DEFAULT.max_report_bytes),
    )
}

fn write_report_bounded(report: ProbeReport, max_bytes: usize) -> io::Result<()> {
    let bytes = bounded_report_line(report, max_bytes)?;
    let mut stdout = io::stdout().lock();
    stdout.write_all(&bytes)?;
    stdout.flush()
}

pub(super) fn bounded_report_line(
    mut report: ProbeReport,
    max_bytes: usize,
) -> io::Result<Vec<u8>> {
    let full = BoundedJson::line(&report, max_bytes)?;
    if full.fits() {
        return Ok(full.bytes);
    }
    let observed = full.total_bytes;
    drop(full);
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
    let bytes = BoundedJson::line(&report, max_bytes)?;
    if bytes.fits() {
        return Ok(bytes.bytes);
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
    let bytes = BoundedJson::line(&minimal, max_bytes)?;
    if !bytes.fits() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Probe byte cap cannot fit a minimal report",
        ));
    }
    Ok(bytes.bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancelled_isolated_probe_only_reports_confined_file_sizes() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("project");
        fs::create_dir(&root).unwrap();
        let outside = dir.path().join("outside.png");
        fs::write(&outside, b"private").unwrap();
        fs::write(root.join("asset.png"), b"asset").unwrap();
        let probe = |path: &str| {
            let request = ProbeRequest {
                protocol_version: PROBE_PROTOCOL_VERSION,
                path: path.into(),
                project_root: Some(root.to_string_lossy().into_owned()),
                limits: ProbeLimits::DEFAULT,
            };
            let report = run_isolated_probe(Path::new("unused"), &[], &request, || true);
            assert_eq!(report.diagnostics[0].code, "nara.probe.cancelled");
            report.file_bytes
        };
        assert_eq!(probe("asset.png"), 5);
        assert_eq!(probe("../outside.png"), 0);
        assert_eq!(probe(outside.to_str().unwrap()), 0);
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside, root.join("link.png")).unwrap();
            assert_eq!(probe("link.png"), 0);
        }
    }
}
