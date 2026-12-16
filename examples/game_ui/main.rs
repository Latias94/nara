//! A standalone Fret menu with an ECS binding, CJK input, sound, and gamepad navigation.

use std::error::Error;

use nara::{
    prelude::*,
    ui::{FretHostBindings, UiSounds},
};

#[cfg(not(target_arch = "wasm32"))]
mod verify;

type ExampleResult<T> = Result<T, Box<dyn Error>>;
const CUE: &str = "audio/pickup";
const CUE_BYTES: &[u8] = include_bytes!("../assets/pickup.wav");

#[derive(Debug, Default, Resource, UiBindable)]
struct Menu {
    callsign: String,
    pulses: u32,
}

#[derive(Resource)]
struct MenuDocument(UiId);

#[cfg(not(target_arch = "wasm32"))]
fn main() -> Result<(), Box<dyn Error>> {
    const USAGE: &str = "Usage: game_ui [--verify-window | --verify --output-dir DIR]";
    let args = std::env::args_os().skip(1).collect::<Vec<_>>();
    match args.as_slice() {
        [] => interactive(false),
        [flag] if flag == "--help" || flag == "-h" => {
            println!("{USAGE}");
            Ok(())
        }
        [flag] if flag == "--verify-window" => interactive(true),
        [verify, output, dir]
            if verify == "--verify" && output == "--output-dir" && !dir.is_empty() =>
        {
            capture(std::path::Path::new(dir))
        }
        _ => Err(USAGE.into()),
    }
}

#[cfg(target_arch = "wasm32")]
#[path = "../common/web_entry.rs"]
mod web_entry;
#[cfg(target_arch = "wasm32")]
web_entry::web_entry!(interactive(false));

#[cfg(not(target_arch = "wasm32"))]
#[path = "../common/showcase_verify.rs"]
mod showcase_verify;

#[cfg(not(target_arch = "wasm32"))]
fn capture(dir: &std::path::Path) -> ExampleResult<()> {
    use nara::render_wgpu::{OffscreenRunner, OffscreenRunnerConfig};

    std::fs::create_dir_all(dir)?;
    let mut app = App::new();
    app.add_plugins(DefaultPlugins::offscreen())?;
    let gpu = OffscreenRunner::request_gpu(None, None)?;
    let timeout = showcase_verify::submission_timeout(
        gpu.adapter().get_info().device_type,
        std::time::Duration::from_secs(30),
    );
    let config = OffscreenRunnerConfig {
        gpu_timeout: timeout,
        readback_timeout: timeout,
        ..Default::default()
    };
    let extent = Extent2d::new(640, 400).unwrap();
    let mut builder = OffscreenRunner::builder(gpu, app, extent, config)?;
    let target = RenderTarget::Image(builder.primary_image().image());
    configure(builder.app_mut(), target)?;
    builder.app_mut().insert_resource(Menu {
        callsign: "Nara Pilot".into(),
        pulses: 3,
    })?;
    let mut runner = builder.start()?;
    let frame = runner.step_frames(3, std::time::Duration::from_millis(17))?;
    runner.write_primary_png(&frame, dir.join("game_ui.png"))?;
    runner.finish()?;
    Ok(())
}

fn interactive(_verify: bool) -> ExampleResult<()> {
    let mut app = App::new();
    let plugins = DefaultPlugins::new("Nara Game UI").with_window_size(640, 400);
    #[cfg(not(target_arch = "wasm32"))]
    let plugins = plugins.without_gamepad();
    app.add_plugins(plugins)?;
    #[cfg(all(
        feature = "gamepad",
        any(windows, target_os = "linux", target_os = "macos")
    ))]
    if !_verify {
        app.add_plugin(nara::input::GamepadPlugin::process_owned(true))?;
    }

    configure(&mut app, RenderTarget::PrimaryWindow)?;
    #[cfg(not(target_arch = "wasm32"))]
    let completion = _verify.then(|| verify::install(&mut app)).transpose()?;
    app.run()?;
    #[cfg(not(target_arch = "wasm32"))]
    if let Some(completion) = completion {
        completion.try_recv()??;
        println!("Nara Game UI verified native menu, gamepad cue, CJK IME, and steady GPU work");
    }
    Ok(())
}

fn configure(app: &mut App, target: RenderTarget) -> ExampleResult<()> {
    // Rebuild with the nara_ui example `rebuild_fretb -- --write`.
    let mut document = UiDocument::from_fretb_with_bindings(
        include_bytes!("menu.fretb"),
        "Menu",
        FretHostBindings {
            externs: vec!["menu.callsign".into(), "menu.pulses".into()],
            actions: vec!["menu.pulse".into()],
            ..Default::default()
        },
    )?;
    document.register_font_face(&FontFace::from_bytes(
        include!("../../tests/integration/builtin_schema_round_trip_font.rs").to_vec(),
        0,
    )?);
    let world = app.world_mut()?;
    let overlay = UiOverlay::new(document).with_target(target);
    let id = overlay.id();
    world.spawn(overlay);
    let sound = AudioClip::from_bytes(CUE_BYTES)?;
    world.resource_mut::<UiSounds>().insert(CUE, sound);
    app.insert_resource(MenuDocument(id))?
        .init_resource::<Menu>()?
        .bind_ui_resource::<Menu>(id, "menu")?
        .add_systems(Update, apply_actions)?;

    Ok(())
}

fn apply_actions(
    id: Res<MenuDocument>,
    mut menu: ResMut<Menu>,
    mut events: MessageReader<UiActionEvent>,
) {
    for event in events.read().filter(|event| event.ui == id.0) {
        if event.name.as_deref() == Some("menu.pulse") {
            menu.pulses = menu.pulses.saturating_add(1);
        }
    }
}
