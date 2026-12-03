#[cfg(any(unix, windows))]
mod args;
#[cfg(any(unix, windows))]
mod camera;
#[cfg(any(unix, windows))]
mod capture;
#[cfg(any(unix, windows))]
mod pixels;

#[cfg(any(unix, windows))]
fn main() -> std::process::ExitCode {
    use std::{
        env,
        io::{self, Write},
        process::ExitCode,
    };

    use serde_json::json;

    let arguments: Vec<_> = env::args_os().skip(1).collect();
    let machine = arguments.iter().any(|arg| arg == "--json");
    let (mut report, code) = match secure_library_search().map(|()| args::parse(arguments)) {
        Err(error) => (
            failure("nara.shot.library_search_failed", &error.to_string()),
            ExitCode::FAILURE,
        ),
        Ok(Ok(args::Command::Version)) => {
            println!("nara-shot {}", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        Ok(Ok(args::Command::Help)) => {
            print!("{}", args::HELP);
            return ExitCode::SUCCESS;
        }
        Ok(Ok(args::Command::Capture(options))) => match capture::run(&options) {
            Ok(report) => {
                let code = if report["ok"] == true {
                    ExitCode::SUCCESS
                } else {
                    ExitCode::FAILURE
                };
                (report, code)
            }
            Err(error) => (failure(error.code(), &error.to_string()), ExitCode::FAILURE),
        },
        Ok(Err(error)) => (
            failure("nara.shot.invalid_arguments", &error),
            ExitCode::from(2),
        ),
    };
    report["schema_version"] = json!(1);
    if machine {
        let stdout = &mut io::stdout().lock();
        if let Err(error) = serde_json::to_writer_pretty(&mut *stdout, &report)
            .map_err(io::Error::other)
            .and_then(|()| writeln!(stdout))
        {
            eprintln!("Could not write capture report: {error}");
            return ExitCode::FAILURE;
        }
    } else {
        if let Some(path) = report["out"].as_str() {
            println!(
                "Captured {} × {} to {path}.",
                report["width"], report["height"]
            );
        }
        if let Some(diagnostics) = report["diagnostics"].as_array() {
            for entry in diagnostics {
                eprintln!(
                    "{}[{}]: {}",
                    entry["severity"].as_str().unwrap_or_default(),
                    entry["code"].as_str().unwrap_or_default(),
                    entry["message"].as_str().unwrap_or_default()
                );
            }
        }
    }
    code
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
fn failure(code: &str, message: &str) -> serde_json::Value {
    serde_json::json!({"ok": false, "diagnostics": [diagnostic(code, "error", message)]})
}

#[cfg(any(unix, windows))]
fn diagnostic(code: &str, severity: &str, message: &str) -> serde_json::Value {
    serde_json::json!({"code": code, "stage": "shot", "severity": severity, "message": message})
}

#[cfg(not(any(unix, windows)))]
fn main() -> std::process::ExitCode {
    eprintln!("nara-shot requires a native host with a WGPU backend.");
    std::process::ExitCode::FAILURE
}
