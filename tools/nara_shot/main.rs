#[cfg(any(unix, windows))]
mod aov;
#[cfg(any(unix, windows))]
mod args;
#[cfg(any(unix, windows))]
mod budget;
#[cfg(any(unix, windows))]
mod camera;
#[cfg(any(unix, windows))]
mod capture;
#[cfg(any(unix, windows))]
mod diff_cli;
#[cfg(any(unix, windows))]
mod evidence;
#[cfg(any(unix, windows))]
mod gi;
#[cfg(any(unix, windows))]
mod pixels;
#[cfg(any(unix, windows))]
mod probes;
#[cfg(any(unix, windows))]
mod readback;
#[cfg(any(unix, windows))]
mod scene_meshes;
#[cfg(any(unix, windows))]
mod som;
#[cfg(any(unix, windows))]
mod ui_preview;

#[cfg(any(unix, windows))]
use nara_dev_protocol::visual_verification as wire;

#[cfg(all(test, any(target_os = "linux", target_os = "macos", windows)))]
mod smoke;

#[cfg(any(unix, windows))]
fn main() -> std::process::ExitCode {
    use std::{
        env,
        io::{self, Write},
        process::ExitCode,
    };

    let arguments: Vec<_> = env::args_os().skip(1).collect();
    let machine = arguments.iter().any(|arg| arg == "--json");
    let (report, code): (wire::CaptureReport, u8) =
        match secure_library_search().map(|()| args::parse(arguments)) {
            Err(error) => (
                failure("nara.shot.library_search_failed", &error.to_string()),
                3,
            ),
            Ok(Ok(args::Command::Version)) => {
                println!("nara-shot {}", env!("CARGO_PKG_VERSION"));
                return ExitCode::SUCCESS;
            }
            Ok(Ok(args::Command::Help)) => {
                print!("{}", args::HELP);
                return ExitCode::SUCCESS;
            }
            Ok(Ok(args::Command::UiPreview(args))) => return ui_preview::run(args, machine),
            Ok(Ok(args::Command::Diff(options))) => match diff_cli::run(options, machine) {
                Ok(code) => return code,
                Err(error) => (failure("nara.shot.diff_failed", &error.to_string()), 1),
            },
            Ok(Ok(args::Command::Budget(options, strict))) => match budget::run(&options, strict) {
                Ok(capture) => {
                    let stdout = &mut io::stdout().lock();
                    return match budget::write_report(&mut *stdout, &capture)
                        .and_then(|()| writeln!(stdout))
                    {
                        Ok(()) => {
                            if capture.ok {
                                ExitCode::SUCCESS
                            } else {
                                ExitCode::FAILURE
                            }
                        }
                        Err(error) => {
                            eprintln!("Could not write budget report: {error}");
                            ExitCode::from(3)
                        }
                    };
                }
                Err(error) => (failure(error.code(), &error.to_string()), error.exit_code()),
            },
            Ok(Ok(args::Command::Capture(options, out))) => match capture::run(&options, &out) {
                Ok(report) => {
                    let code = u8::from(!report.ok);
                    (report, code)
                }
                Err(error) => (failure(error.code(), &error.to_string()), error.exit_code()),
            },
            Ok(Err(error)) => (failure("nara.shot.invalid_arguments", &error), 2),
        };
    if machine {
        let stdout = &mut io::stdout().lock();
        let kind = match code {
            1 => Some("domain"),
            2 => Some("usage"),
            3 => Some("tool"),
            _ => None,
        };
        let encoded = serde_json::to_value(&report).and_then(|mut payload| {
            if let Some(kind) = kind {
                payload["failure_kind"] = kind.into();
            }
            serde_json::to_writer(&mut *stdout, &payload)
        });
        if let Err(error) = encoded
            .map_err(io::Error::other)
            .and_then(|()| writeln!(stdout))
        {
            eprintln!("Could not write capture report: {error}");
            return ExitCode::from(3);
        }
    } else {
        if let Some(evidence) = report.evidence {
            for view in evidence.views {
                println!(
                    "Captured {} × {} to {}.",
                    evidence.width, evidence.height, view.image.out
                );
            }
        }
        for entry in report.diagnostics {
            eprintln!(
                "{}[{}]: {}",
                entry.severity.name(),
                entry.code,
                entry.message
            );
        }
    }
    ExitCode::from(code)
}

#[cfg(windows)]
fn secure_library_search() -> std::io::Result<()> {
    use windows_sys::Win32::System::LibraryLoader::{
        LOAD_LIBRARY_SEARCH_DEFAULT_DIRS, SetDefaultDllDirectories, SetDllDirectoryW,
    };

    let empty = [0_u16];
    if unsafe { SetDllDirectoryW(empty.as_ptr()) } == 0
        || unsafe { SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_DEFAULT_DIRS) } == 0
    {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(unix)]
fn secure_library_search() -> std::io::Result<()> {
    Ok(())
}

#[cfg(any(unix, windows))]
fn failure(code: &str, message: &str) -> wire::CaptureReport {
    wire::CaptureReport {
        schema_version: 1,
        ok: false,
        diagnostics: vec![diagnostic(code, wire::CaptureSeverity::Error, message)],
        evidence: None,
    }
}

#[cfg(any(unix, windows))]
fn diagnostic(
    code: &str,
    severity: wire::CaptureSeverity,
    message: &str,
) -> wire::CaptureDiagnostic {
    wire::CaptureDiagnostic {
        code: code.into(),
        stage: "shot".into(),
        severity,
        message: message.into(),
        asset_id: None,
    }
}

#[cfg(not(any(unix, windows)))]
fn main() -> std::process::ExitCode {
    eprintln!("nara-shot requires a native host with a WGPU backend.");
    std::process::ExitCode::from(3)
}
