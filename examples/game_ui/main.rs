//! A standalone Fret menu with an ECS binding, CJK input, sound, and gamepad navigation.

use std::error::Error;

use nara::{
    prelude::*,
    ui::{UiSounds, data::UiBlueprint},
};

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

fn main() -> ExampleResult<()> {
    let verify = match std::env::args().nth(1).as_deref() {
        None => false,
        Some("--verify-window") => true,
        Some(flag) => return Err(format!("unknown option {flag}").into()),
    };
    let mut app = App::new();
    app.add_plugins(
        DefaultPlugins::new("Nara Game UI")
            .with_window_size(640, 400)
            .without_gamepad(),
    )?;
    #[cfg(all(
        feature = "gamepad",
        any(windows, target_os = "linux", target_os = "macos")
    ))]
    if !verify {
        app.add_plugin(nara::input::GamepadPlugin::process_owned(true))?;
    }

    let manifest =
        b"[package]\nname = 'game_ui'\nversion = '1.0.0'\nrole = 'app'\nentry = 'menu.fret'\n";
    let menu = UiBlueprint::from_package_files(
        "",
        [
            ("fret.toml", manifest.as_slice()),
            ("menu.fret", include_bytes!("menu.fret").as_slice()),
            ("audio/pickup.wav", CUE_BYTES),
        ]
        .map(|(path, bytes)| (path.to_owned(), bytes.to_vec())),
    )?;
    let mut document = UiDocument::new(menu, "Menu")?;
    document.register_font_face(&FontFace::from_bytes(
        include_bytes!("../../reference-game/assets/fonts/NotoSansSC-Callsign.otf").to_vec(),
        0,
    )?);
    let world = app.world_mut()?;
    let overlay = UiOverlay::new(document);
    let id = overlay.id();
    world.spawn(overlay);
    let sound = AudioClip::from_bytes(CUE_BYTES)?;
    world.resource_mut::<UiSounds>().insert(CUE, sound);
    app.insert_resource(MenuDocument(id))?
        .init_resource::<Menu>()?
        .bind_ui_resource::<Menu>(id, "menu")?
        .add_systems(Update, apply_actions)?;

    let completion = verify.then(|| verify::install(&mut app)).transpose()?;
    app.run()?;
    if let Some(completion) = completion {
        completion.try_recv()??;
        println!("Nara Game UI verified native menu, gamepad cue, CJK IME, and steady GPU work");
    }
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
