//! Night Relay — retained controls, virtual quests, input prompts and a shaped transmission.

mod panel;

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
    cursor: f32,
    position: String,
    #[ui(skip)]
    selected: u32,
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
            verify::capture(std::path::Path::new(dir))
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
        completion
            .try_recv()
            .map_err(|_| "the window closed before menu verification completed")??;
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
            externs: Menu::FIELDS
                .iter()
                .map(|field| format!("menu.{field}"))
                .collect(),
            actions: vec!["menu.pulse".into()],
            ..Default::default()
        },
    )?;
    document.register_font_face(&FontFace::from_bytes(
        include!("../../tests/integration/builtin_schema_round_trip_font.rs").to_vec(),
        0,
    )?);
    // Inter covers the emoji presentation sequences in Orion's transmissions.
    document.register_font_face(&FontFace::from_bytes(
        include_bytes!("../../crates/nara_ui/assets/fret-ui-app/fonts/InterVariable.ttf").to_vec(),
        0,
    )?);
    let world = app.world_mut()?;
    let mut bindings = ActionMapBuilder::gameplay();
    bindings
        .default_navigation()?
        .bind_key("advance", KeyCode::KeyF)?
        .bind_gamepad_button("advance", GamepadButton::West)?;
    world.insert_resource(ActionMaps::new(bindings.build()?));

    // A short falling sine click for selection and radio, independent of the pickup cue.
    use nara::audio::synth::{Oscillator, Waveform, declick_mono};
    let mut osc = Oscillator::new(48_000, Waveform::Sine);
    let mut samples = [0.; 1680];
    for (i, sample) in samples.iter_mut().enumerate() {
        let t = i as f32 / 1680.;
        *sample = osc.sample_at(980. - 560. * t) * 0.17 * (1. - t).powi(3);
    }
    declick_mono(&mut samples, 48_000, 0.001);
    let tick = add_asset(world, AudioClip::from_mono_f32(48_000, &samples)?)?;
    world.insert_resource(panel::Panel::mount(&mut document, tick).map_err(|err| err.to_string())?);
    let overlay = UiOverlay::new(document).with_target(target);
    let id = overlay.id();
    world.spawn(overlay);
    let sound = AudioClip::from_bytes(CUE_BYTES)?;
    world.resource_mut::<UiSounds>().insert(CUE, sound);
    app.insert_resource(MenuDocument(id))?
        .init_resource::<Menu>()?
        .bind_ui_resource::<Menu>(id, "menu")?;
    install_systems(app)?;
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

fn install_systems(app: &mut App) -> Result<(), PluginError> {
    app.add_systems(
        First,
        panel::scroll
            .after(InputSet::CaptureInput)
            .before(InputSet::RouteUi),
    )?
    .add_systems(
        Update,
        (apply_actions, panel::present, panel::prompts).chain(),
    )?;
    Ok(())
}

#[cfg(test)]
#[test]
fn game_ui_schedules_have_no_ambiguities() {
    let mut app = App::new();
    install_systems(&mut app).unwrap();
    for stage in [Update, FixedUpdate] {
        let report = app.inspect_schedule(stage).unwrap();
        assert_eq!(
            report.health,
            nara::app::ScheduleHealth::Clean,
            "{report:#?}"
        );
    }
}
