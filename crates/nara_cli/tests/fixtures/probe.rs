//! Select the protocol by the executable name installed in the private project.
use std::{env, process::ExitCode};

mod budget_probe;
mod run_probe;
mod shot_probe;
mod verify_probe;

fn main() -> ExitCode {
    let exe = env::current_exe().unwrap();
    match exe.file_stem().and_then(|name| name.to_str()) {
        Some("budget-probe") => budget_probe::main(),
        Some("cargo-probe") => run_probe::main(),
        Some("probe") => shot_probe::main(),
        Some("verify-probe") => {
            verify_probe::main();
            ExitCode::SUCCESS
        }
        _ => panic!("unknown fixture executable: {exe:?}"),
    }
}
