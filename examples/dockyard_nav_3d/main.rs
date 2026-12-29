//! Ironquay Dockyard. The renderer observes a separate, rewindable fixed world.
#![forbid(unsafe_code)]

mod ferry;
mod flow;
mod models;
#[cfg(any(test, not(target_arch = "wasm32")))]
mod proofs;
mod rollback;
mod scene;
#[cfg(not(target_arch = "wasm32"))]
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "The shared CLI also supports benchmarks")
)]
#[path = "../common/showcase_cli.rs"]
mod showcase_cli;
#[cfg(not(target_arch = "wasm32"))]
#[path = "../common/showcase_verify.rs"]
mod showcase_verify;
mod sim;
#[cfg(test)]
mod tests;
#[cfg(not(target_arch = "wasm32"))]
mod verify;
#[cfg(target_arch = "wasm32")]
#[path = "../common/web_entry.rs"]
mod web_entry;
#[cfg(target_arch = "wasm32")]
web_entry::web_entry!(interactive());

use nara::prelude::*;
use scene::{Frame, Scene, View};
use sim::Yard;
use std::{error::Error, time::Duration};

type DemoResult<T = ()> = Result<T, Box<dyn Error>>;
const STEP: Duration = Duration::from_nanos(33_333_333);
const TITLE: &str = "Ironquay Dockyard";
const CONTROLS: &str = "1–4 Cameras · B Drop Crates · H Hazard Zone · G Ferry Cycle · R 60-Tick Rollback · V Overlay · Space Pause · F3 Debug HUD";

#[derive(Resource, Default)]
struct Controls {
    view: View,
    paused: bool,
    hide_overlay: bool,
    parity_until: u64,
}
fn input(
    keys: Res<ButtonInput<KeyCode>>,
    mut controls: ResMut<Controls>,
    mut yard: NonSendMut<Yard>,
) -> SystemResult {
    use KeyCode::*;
    for (key, view) in [Digit1, Digit2, Digit3, Digit4].into_iter().zip(View::ALL) {
        if keys.just_pressed(key) {
            controls.view = view;
        }
    }
    if keys.just_pressed(Space) {
        controls.paused = !controls.paused;
    }
    if keys.just_pressed(KeyV) {
        controls.hide_overlay = !controls.hide_overlay;
    }
    if keys.just_pressed(KeyB) {
        yard.drop_or_reset().map_err(|e| e.to_string())?;
    }
    if keys.just_pressed(KeyH) {
        yard.hazard().map_err(|e| e.to_string())?;
    }
    if keys.just_pressed(KeyG) {
        yard.state.ferry.cycle();
    }
    if keys.just_pressed(KeyR) {
        yard.rollback().map_err(|e| e.to_string())?;
        controls.parity_until = yard.tick() + 60;
    }
    Ok(())
}
fn simulate(mut yard: NonSendMut<Yard>, controls: Res<Controls>) -> SystemResult {
    if !controls.paused {
        yard.step().map_err(|e| e.to_string())?;
    }
    Ok(())
}
fn present(w: &mut World) {
    let controls = w.resource::<Controls>();
    let y = w.non_send::<Yard>();
    Frame::sample(
        y,
        controls.view,
        !controls.hide_overlay,
        y.tick() < controls.parity_until,
    )
    .apply(w);
}
fn install(app: &mut App) -> DemoResult {
    app.insert_resource(FixedTime::new(STEP)?)?
        .init_resource::<Controls>()?
        .insert_resource(DebugHudConfig::default())?;
    app.world_mut()?.insert_non_send(Yard::new()?);
    app.add_systems(Update, input)?
        .add_systems(FixedUpdate, simulate.in_set(FixedSimSet::GameplayIntent))?
        .add_systems(
            PostUpdate,
            present.before(SpatialSet::SpatialPropagateInitial),
        )?;
    Ok(())
}
fn interactive() -> DemoResult {
    let mut app = App::new();
    app.add_plugins(
        DefaultPlugins::new(format!("{TITLE}   |   {CONTROLS}"))
            .with_window_size(1280, 720)
            .without_gamepad(),
    )?;
    install(&mut app)?;
    Scene::build(app.world_mut()?, RenderTarget::PrimaryWindow)?;
    println!("{TITLE}\n{CONTROLS}");
    app.run()?;
    Ok(())
}
#[cfg(not(target_arch = "wasm32"))]
fn main() -> DemoResult {
    use showcase_cli::Mode;
    let help = format!(
        "{TITLE}\n\nUsage:\n  dockyard_nav_3d [--verify [--output-dir DIR]]\n  dockyard_nav_3d --help\n\n{CONTROLS}"
    );
    match showcase_cli::parse(
        &help,
        showcase_cli::Options::default(),
        |_, _| unreachable!(),
    ) {
        Some(Mode::Interactive) => interactive(),
        Some(Mode::Verify { output_dir }) => verify::run(output_dir.as_deref()),
        Some(Mode::Bench { .. }) => unreachable!(),
        None => Ok(()),
    }
}
