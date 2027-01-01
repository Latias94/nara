#[cfg(any(unix, windows))]
mod args;
#[cfg(any(unix, windows))]
mod diff_cli;
#[cfg(any(unix, windows))]
mod ui_preview;

#[cfg(any(unix, windows))]
use nara_dev_capture::shot::{self as capture, budget, diagnostic};
#[cfg(any(unix, windows))]
use nara_dev_protocol::visual_verification as wire;

#[cfg(all(test, any(target_os = "linux", target_os = "macos", windows)))]
mod smoke;

#[cfg(any(unix, windows))]
fn main() -> std::process::ExitCode {
    use std::{env, process::ExitCode};

    let arguments: Vec<_> = env::args_os().skip(1).collect();
    use args::OutputFormat;
    // Preserve the requested encoding even when clap rejects the command.
    let mut output = OutputFormat::Human;
    let mut previous_format = false;
    for arg in arguments.iter().take_while(|a| *a != "--") {
        match arg.to_str() {
            Some("--json" | "--format=json") => output = OutputFormat::Json,
            Some("--format=json-lines") => output = OutputFormat::JsonLines,
            Some("json") if previous_format => output = OutputFormat::Json,
            Some("json-lines") if previous_format => output = OutputFormat::JsonLines,
            _ => (),
        }
        previous_format = arg == "--format";
    }
    let (report, code): (wire::CaptureReport, u8) =
        match secure_library_search().map(|()| args::parse(arguments)) {
            Err(error) => (
                failure("nara.shot.library_search_failed", &error.to_string()),
                3,
            ),
            Ok(Ok(args::Command::Display(message))) => {
                print!("{message}");
                return ExitCode::SUCCESS;
            }
            Ok(Ok(args::Command::UiPreview(args))) => return ui_preview::run(args, output),
            Ok(Ok(args::Command::Diff(options))) => match diff_cli::run(options, output) {
                Ok(code) => return code,
                Err(error) => (
                    failure("nara.shot.diff_failed", &error.to_string()),
                    diff_cli::exit_code(error.failure_kind()),
                ),
            },
            Ok(Ok(args::Command::Budget(options, profile))) => {
                match budget::run_with_profile(&options, profile.as_deref()) {
                    Ok(result) => {
                        let code = u8::from(!result.ok);
                        if output.machine() {
                            return write_json(
                                serde_json::to_value(budget::report(&result)),
                                code,
                                output,
                            );
                        }
                        println!("Budget capture: {} samples", result.samples.len());
                        for diagnostic in result.diagnostics {
                            eprintln!("{}: {}", diagnostic.code, diagnostic.message);
                        }
                        return ExitCode::from(code);
                    }
                    Err(error) => (failure(error.code(), &error.to_string()), error.exit_code()),
                }
            }
            Ok(Ok(args::Command::Capture(options, out))) => match capture::run(&options, &out) {
                Ok(report) => {
                    let code = u8::from(!report.ok);
                    (report, code)
                }
                Err(error) => (failure(error.code(), &error.to_string()), error.exit_code()),
            },
            Ok(Err(error)) => (failure("nara.shot.invalid_arguments", &error), 2),
        };
    if output.machine() {
        return write_json(serde_json::to_value(&report), code, output);
    }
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

#[cfg(not(any(unix, windows)))]
fn main() -> std::process::ExitCode {
    eprintln!("nara-shot requires a native host with a WGPU backend.");
    std::process::ExitCode::from(3)
}

#[cfg(any(unix, windows))]
fn write_json(
    report: serde_json::Result<serde_json::Value>,
    code: u8,
    output: args::OutputFormat,
) -> std::process::ExitCode {
    use std::io::{self, Write};
    let stdout = &mut io::stdout().lock();
    let kind = match code {
        1 => Some("domain"),
        2 => Some("usage"),
        3 => Some("tool"),
        _ => None,
    };
    let encoded = report.and_then(|mut payload| {
        payload["exit_code"] = code.into();
        if let Some(kind) = kind {
            payload["failure_kind"] = kind.into();
        }
        if output == args::OutputFormat::JsonLines {
            if let Some(serde_json::Value::Array(entries)) = payload
                .as_object_mut()
                .and_then(|map| map.remove("diagnostics"))
            {
                for mut entry in entries {
                    entry["type"] = "diagnostic".into();
                    serde_json::to_writer(&mut *stdout, &entry)?;
                    writeln!(stdout).map_err(serde_json::Error::io)?;
                }
            }
            payload["type"] = "summary".into();
        }
        serde_json::to_writer(&mut *stdout, &payload)
    });
    if let Err(error) = encoded
        .map_err(io::Error::other)
        .and_then(|()| writeln!(stdout))
        .and_then(|()| stdout.flush())
    {
        eprintln!("Could not write capture report: {error}");
        return std::process::ExitCode::from(3);
    }
    std::process::ExitCode::from(code)
}
