#[cfg(not(target_arch = "wasm32"))]
use std::error::Error;

#[cfg(all(not(target_arch = "wasm32"), feature = "editor-play"))]
const USAGE: &str = "game [--verify-gallery <DIR> | --verify-first-present | --verify-gameplay | --verify-r1 <save-dir> | --verify-r2 <save-dir> | --verify-r3 <save-dir> | --verify-dw9-input <save-dir> | --verify-replay | --record-replay <log.json> | --editor-play <scene-path>]";
#[cfg(all(not(target_arch = "wasm32"), not(feature = "editor-play")))]
const USAGE: &str = "game [--verify-gallery <DIR> | --verify-first-present | --verify-gameplay | --verify-r1 <save-dir> | --verify-r2 <save-dir> | --verify-r3 <save-dir> | --verify-dw9-input <save-dir> | --verify-replay | --record-replay <log.json>]";

#[cfg(target_arch = "wasm32")]
fn main() {
    match nara_reference_game::desktop::web_app() {
        Ok(mut app) => {
            // The Winit runner reports failures once it owns the app.
            let _ = app.run();
        }
        Err(error) => nara::window::report_web_error(&error.to_string()),
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn main() -> Result<(), Box<dyn Error>> {
    let arguments = std::env::args_os().skip(1).collect::<Vec<_>>();
    if nara_reference_game::replay_probe::dispatch(&arguments)? {
        return Ok(());
    }
    let mut arguments = arguments.into_iter();
    let argument = arguments.next();
    let option = argument.as_deref().and_then(std::ffi::OsStr::to_str);
    let operand = arguments.next();
    match (option, operand) {
        (None, None) if argument.is_none() => nara_reference_game::desktop::run(false),
        (Some("--verify-first-present"), None) => nara_reference_game::desktop::run(true),
        (Some("--verify-gameplay"), None) => nara_reference_game::desktop::verify_gameplay(),
        (Some("--verify-gallery"), Some(directory))
            if arguments.next().is_none() && !directory.is_empty() =>
        {
            nara_reference_game::desktop::verify_gallery(std::path::Path::new(&directory))
        }
        (Some("--verify-r1"), Some(directory)) if arguments.next().is_none() => {
            nara_reference_game::desktop::verify_r1(std::path::Path::new(&directory))
        }
        (Some("--verify-r2"), Some(directory)) if arguments.next().is_none() => {
            nara_reference_game::desktop::verify_r2(std::path::Path::new(&directory))
        }
        (Some("--verify-dw9-input"), Some(directory)) if arguments.next().is_none() => {
            nara_reference_game::desktop::verify_dw9_input(std::path::Path::new(&directory))
        }
        (Some("--verify-r3"), Some(directory)) if arguments.next().is_none() => {
            nara_reference_game::desktop::verify_r3(std::path::Path::new(&directory))
        }
        #[cfg(feature = "editor-play")]
        (Some("--editor-play"), Some(scene)) if arguments.next().is_none() => {
            nara_reference_game::desktop::run_editor_play(std::path::Path::new(&scene))
        }
        (Some("--help" | "-h"), None) => {
            println!("Usage: {USAGE}");
            Ok(())
        }
        _ => Err(format!("usage: {USAGE}").into()),
    }
}
