//! Resonance Stage. The same live console drives the desktop, browser and offscreen studio.
#[cfg(not(target_arch = "wasm32"))]
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "No benchmark mode or custom CLI flags")
)]
#[path = "../common/showcase_cli.rs"]
mod showcase_cli;
#[cfg(not(target_arch = "wasm32"))]
#[path = "../common/showcase_verify.rs"]
mod showcase_verify;
mod sound;
mod stage;
#[cfg(not(target_arch = "wasm32"))]
mod verify;

use nara::{audio::MusicDirector, prelude::*};
use sound::{Desk, PRESETS, STATES};
use std::{error::Error, time::Duration};

type LabResult<T = ()> = Result<T, Box<dyn Error>>;
const STEP: Duration = Duration::from_nanos(16_666_667);
const TITLE: &str = "Resonance Stage";
const KEYS: &str = "1 Studio Flat   2 Cathedral Hall   3 Lo-Fi Radio   M Music state   S Stinger   B Acoustic door\n5 Bell Chime   6 Brass Stab   7 Laser Glide   8 Snare Burst";

#[derive(Resource, UiBindable, Default)]
struct Console {
    master: f32,
    music: f32,
    sfx: f32,
    send: f32,
    peak: String,
    duck: String,
    state: String,
    preset: String,
    door: String,
    response: String,
    cue: String,
    sealed: bool,
}

fn db(gain: f32) -> f32 {
    20. * gain.max(0.00001).log10()
}

fn display_db(gain: f32) -> f32 {
    let value = db(gain);
    if value.abs() < 0.05 { 0. } else { value }
}

fn peaks(mixer: &AudioMixer) -> [f32; 4] {
    let meters = mixer.meter_snapshot();
    ["master", "music", "sfx", "reverb"].map(|name| {
        let m = meters
            .get(&AudioBusId::new(name))
            .copied()
            .unwrap_or_default();
        m.peak_left.max(m.peak_right)
    })
}

fn controls(world: &mut World) {
    use KeyCode::*;
    for key in [
        Digit1, Digit2, Digit3, KeyM, KeyS, KeyB, Digit5, Digit6, Digit7, Digit8,
    ] {
        if world.resource::<ButtonInput<KeyCode>>().just_pressed(key)
            && let Err(e) = sound::press(world, key)
        {
            eprintln!("{key:?}: {e}");
        }
    }
}

fn motor(
    time: Res<FixedTime>,
    mut desk: ResMut<Desk>,
    stage: Res<stage::Stage>,
    mut poses: Query<&mut Transform>,
) {
    let dir = if desk.closed { 1. } else { -1. };
    let u = (desk.travel + dir * time.delta_seconds() * 1.8).clamp(0., 1.);
    if desk.travel != u {
        desk.travel = u;
        poses.get_mut(stage.door).unwrap().translation.z =
            stage::PARK * (1. - u * u * (3. - 2. * u));
    }
}

fn monitor(world: &mut World) {
    let stage = *world.resource::<stage::Stage>();
    let desk = world.resource::<Desk>();
    let mixer = world.resource::<AudioMixer>();
    let transport = world.resource::<MusicDirector>().snapshot();
    let signal = world.get::<AudioPlayback>(stage.emitter).unwrap();
    let blocked = world
        .get::<AudioOcclusion3d>(stage.emitter)
        .unwrap()
        .occlusion_factor
        > 0.5;
    let response = match (signal.effective_gain(), signal.occlusion_cutoff_hz()) {
        (Some(g), Some(hz)) => format!("{:.1} dB    /    LPF  {hz:.0} Hz", display_db(g)),
        _ => "Awaiting audio".into(),
    };
    let raw = peaks(mixer);
    // Fast attack, 48 dB/s falloff so short impulses remain legible.
    let prev = world.resource::<Console>();
    let fall = world.resource::<VirtualTime>().delta_seconds() * (48. / 54.);
    let mut levels = [prev.master, prev.music, prev.sfx, prev.send];
    for (level, value) in levels.iter_mut().zip(raw) {
        *level = (1. + db(value) / 54.).max(*level - fall).clamp(0., 1.);
    }
    let [master, music, sfx, send] = levels;
    let state = transport.state_id.unwrap_or(0) as usize;
    let gain = mixer.sidechain_gain("music").unwrap_or(1.);
    let preset = desk.preset;
    let console = Console {
        master,
        music,
        sfx,
        send,
        peak: format!("{:.1}", db(raw[0])),
        duck: format!("Duck  {:.1} dB", display_db(gain)),
        state: STATES[state].into(),
        preset: PRESETS[preset].into(),
        sealed: blocked,
        response,
        door: match desk.travel {
            0. => "OPEN",
            1. => "SEALED",
            _ if desk.closed => "CLOSING",
            _ => "OPENING",
        }
        .into(),
        cue: if let Some(next) = transport.pending_id {
            if Some(next) == transport.state_id {
                "Stinger queued".into()
            } else {
                format!("Next   /   {}", STATES[next as usize])
            }
        } else {
            format!("120 BPM    /    {}:4", transport.beat % 4 + 1)
        },
    };
    stage.animate(world, raw, blocked, preset);
    *world.resource_mut::<Console>() = console;
}

fn setup(app: &mut App, target: RenderTarget) -> LabResult {
    app.insert_resource(FixedTime::new(STEP)?)?;
    let world = app.world_mut()?;
    let clip = sound::install(world)?;
    stage::build(world, target, clip)?;
    let document = UiDocument::from_fretb_with_bindings(
        include_bytes!("hud.fretb"),
        "Console",
        FretHostBindings {
            externs: Console::FIELDS.iter().map(|s| s.to_string()).collect(),
            ..Default::default()
        },
    )?;
    let id = world
        .non_send_mut::<Ui>()
        .mount(document, UiSurfaceMode::ScreenOverlay { target });
    app.init_resource::<Console>()?
        .bind_ui_resource::<Console>(id, "")?
        .add_systems(FixedUpdate, motor.in_set(FixedUpdateSet::Prepare))?
        .add_systems(Update, (controls, monitor).chain())?;
    Ok(())
}

fn interactive() -> LabResult {
    let mut app = App::new();
    app.add_plugins(
        DefaultPlugins::new(TITLE)
            .with_window_size(1280, 720)
            .without_gamepad(),
    )?;
    setup(&mut app, RenderTarget::PrimaryWindow)?;
    println!("{TITLE}\n{KEYS}");
    app.run()?;
    Ok(())
}

#[cfg(not(target_arch = "wasm32"))]
fn main() -> LabResult {
    use showcase_cli::Mode;
    let help =
        format!("{TITLE}\nUsage: audio_lab [--verify [--output-dir DIR]] | --help\n\n{KEYS}");
    match showcase_cli::parse(&help, Default::default(), |_, _| unreachable!()) {
        Some(Mode::Interactive) => interactive(),
        Some(Mode::Verify { output_dir }) => verify::run(output_dir.as_deref()),
        Some(Mode::Bench { .. }) => unreachable!(),
        None => Ok(()),
    }
}
#[cfg(target_arch = "wasm32")]
#[path = "../common/web_entry.rs"]
mod web_entry;
#[cfg(target_arch = "wasm32")]
web_entry::web_entry!(interactive());
