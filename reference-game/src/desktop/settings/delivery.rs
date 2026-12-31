//! The authored game, settings and controls share a headless app and real file slots.
use std::{error::Error, fs, time::Duration};

use nara::{
    app::{FrameIntent, FrameIntentSet},
    ecs::schedule::IntoScheduleConfigs,
    input::{
        ActionState, ActiveInputDevice,
        ButtonTransitionPhase::{Pressed, Released},
        GamepadButton, GamepadInputKind, InputBinding, InputDeviceKind, InputEdge, InputEdgeKind,
        InputWindowId, KeyCode,
    },
    prelude::{App, FixedTime, FixedUpdate, FixedUpdateSet, Vec2},
};

use super::*;
use crate::{
    PilotInput, Round, RoundStatus,
    arena::{CELL_COUNT, source},
    campaign::{Campaign, PROGRESS_SLOT, SaveSnapshot, Sector},
    headless::delivery::{campaign_app, edit_sectors, stage_project, verify_bindings},
    route::{self, ESCAPE_ROUTE, SECOND_ESCAPE_ROUTE, STEP, at},
    simulation::{FlightClock, GameplayActive, gameplay_active, read_pilot_actions},
};

fn pilot_settings() -> Settings {
    let mut settings = Settings {
        quality: RenderQualityTier::Medium,
        master: 0.375,
        sfx: 0.625,
        shake: false,
        ..Default::default()
    };
    settings.set_callsign("Relay-夜航");
    settings
        .rebind(
            BindingSlot {
                action: ControlAction::Pause,
                device: BindDevice::Keyboard,
            },
            InputBinding::Key(KeyCode::KeyP),
        )
        .unwrap();
    settings
        .rebind(
            BindingSlot {
                action: ControlAction::Restart,
                device: BindDevice::Gamepad,
            },
            InputBinding::GamepadButton(GamepadButton::North.code()),
        )
        .unwrap();
    settings
}

#[test]
fn old_slots_resume_in_the_renamed_sector() -> Result<(), Box<dyn Error>> {
    let project = stage_project()?;
    let saves = tempfile::tempdir_in(std::env::temp_dir())?;
    let store = || SaveStore::in_dir(saves.path());
    let open = || Campaign::load(store(), PROGRESS_SLOT);
    let mut app = campaign_app(project.path(), open()?)?;
    let world = app.world_mut()?;
    install(world, Some(store())).unwrap();
    let expected = pilot_settings();
    world.insert_resource(expected.clone());
    apply(world).unwrap();
    save(world).unwrap();
    world
        .resource_mut::<ManagedSaveSlot<SettingsSnapshot>>()
        .flush_blocking()?;

    route::follow_points(
        &mut app,
        ESCAPE_ROUTE.map(|(column, row)| at(column, row)),
        &mut route::step,
    )?;
    let round = app.world().resource::<Round>();
    assert_eq!(round.status(), RoundStatus::Escaped);
    let first = SaveSnapshot {
        sector_one_best_ms: Some(round.elapsed.as_millis() as u64),
        sector_two_best_ms: None,
    };
    app.world_mut()?
        .resource_mut::<Campaign>()
        .flush_save_blocking();
    app.finish().map_err(|_| "could not retire original app")?;

    // File names are derived from slot keys. Keep the exact files and bytes across the edit.
    let mut slots = Vec::new();
    for entry in fs::read_dir(saves.path())? {
        let path = entry?.path();
        if path.to_string_lossy().ends_with(".slot.nsav") {
            slots.push((fs::read(&path)?, path));
        }
    }
    assert_eq!(slots.len(), 2);
    edit_sectors(project.path())?;
    let campaign = open()?;
    assert_eq!(campaign.progress, first);
    assert_eq!(campaign.latest_unlocked(), Sector::Two);
    assert_eq!(campaign.sector, Sector::Two);
    let mut resumed = campaign_app(project.path(), campaign)?;
    install(resumed.world_mut()?, Some(store())).unwrap();
    assert_eq!(resumed.world().resource::<Settings>(), &expected);
    assert_eq!(
        *resumed.world().resource::<RenderQualityTier>(),
        expected.quality
    );
    verify_bindings(&resumed, Sector::Two)?;
    for (bytes, path) in slots {
        assert_eq!(fs::read(path)?, bytes);
    }

    route::follow_points(&mut resumed, SECOND_ESCAPE_ROUTE, &mut route::step)?;
    let round = resumed.world().resource::<Round>();
    assert_eq!(round.status(), RoundStatus::Escaped);
    assert_eq!(round.collected(), CELL_COUNT);
    let completed = SaveSnapshot {
        sector_two_best_ms: Some(round.elapsed.as_millis() as u64),
        ..first
    };
    resumed
        .world_mut()?
        .resource_mut::<Campaign>()
        .flush_save_blocking();
    assert_eq!(open()?.progress, completed);
    resumed
        .finish()
        .map_err(|_| "could not retire resumed app")?;
    Ok(())
}

const PAD: u64 = 7;

fn send(app: &mut App, edges: impl IntoIterator<Item = InputEdgeKind>) {
    for kind in edges {
        app.world_mut().unwrap().write_message(InputEdge::new(
            InputWindowId::PRIMARY,
            InputSeatId::PRIMARY,
            kind,
        ));
    }
}

fn check_device(app: &App, device: InputDeviceKind) {
    let world = app.world();
    let active = world.resource::<ActiveInputDevice>().primary();
    assert_eq!(active, device);
    let settings = world.resource::<Settings>();
    let prompt = settings.prompt(active);
    match active {
        InputDeviceKind::KeyboardMouse => {
            assert!(prompt.contains("W/A/S/D") && prompt.contains("P  Pause"));
            assert!(prompt.contains("R / Enter  Retry"));
        }
        InputDeviceKind::Gamepad(_) => {
            assert!(prompt.contains("Left Stick / D-Pad") && prompt.contains("Start  Pause"));
            assert!(prompt.contains("North  Retry"));
        }
    }
    let maps = world.resource::<ActionMaps>();
    assert_eq!(
        maps.primary().unwrap().bindings(),
        pilot_settings().action_map().unwrap().bindings()
    );
    assert!(!world.resource::<PilotInput>().restart);
}

#[test]
fn device_switches_preserve_movement_pause_and_retry() -> Result<(), Box<dyn Error>> {
    let mut app = campaign_app(source::test_root(), Campaign::default())?;
    let world = app.world_mut()?;
    world.insert_resource(pilot_settings());
    install(world, None).unwrap();
    let mut clock = FlightClock::default();
    clock.set_playing(world, true).unwrap();
    app.add_systems(
        FrameIntent,
        (move |world: &mut World| {
            if world.resource::<ActionState>().just_pressed("pause") {
                let playing = world.resource::<GameplayActive>().0;
                clock.set_playing(world, !playing).unwrap();
            }
        })
        .in_set(FrameIntentSet::Collect),
    )?
    .add_systems(
        FixedUpdate,
        read_pilot_actions
            .in_set(FixedUpdateSet::Prepare)
            .run_if(gameplay_active),
    )?;

    let key = |key, phase| InputEdgeKind::Key { key, phase };
    let pad = |button, phase| InputEdgeKind::Gamepad {
        gamepad: PAD,
        kind: GamepadInputKind::Button { button, phase },
    };
    let keyboard = InputDeviceKind::KeyboardMouse;
    let gamepad = InputDeviceKind::Gamepad(PAD);
    let position = |app: &App| app.world().resource::<Round>().position();
    let start = position(&app);
    send(&mut app, [key(KeyCode::KeyD, Pressed)]);
    app.step_fixed(STEP)?;
    check_device(&app, keyboard);
    let right = position(&app);
    assert!(right.x > start.x && right.y == start.y);
    send(
        &mut app,
        [
            key(KeyCode::KeyD, Released),
            pad(GamepadButton::DPadDown, Pressed),
        ],
    );
    app.step_fixed(STEP)?;
    check_device(&app, gamepad);
    let down = position(&app);
    assert!(down.x == right.x && down.y < right.y);

    let paused = app.world().resource::<Round>().clone();
    let tick = app.world().resource::<FixedTime>().tick();
    send(&mut app, [key(KeyCode::KeyP, Pressed)]);
    app.update_with_delta(Duration::ZERO)?;
    check_device(&app, keyboard);
    assert!(!app.world().resource::<GameplayActive>().0);
    assert_eq!(app.world().resource::<PilotInput>().movement, Vec2::ZERO);
    send(&mut app, [pad(GamepadButton::DPadDown, Released)]);
    app.update_with_delta(STEP * 3)?;
    assert_eq!(app.world().resource::<FixedTime>().tick(), tick);
    assert_eq!(app.world().resource::<Round>(), &paused);
    send(&mut app, [key(KeyCode::KeyP, Released)]);
    app.update_with_delta(Duration::ZERO)?;
    send(&mut app, [pad(GamepadButton::Start, Pressed)]);
    app.update_with_delta(Duration::ZERO)?;
    check_device(&app, gamepad);
    assert!(app.world().resource::<GameplayActive>().0);
    send(&mut app, [pad(GamepadButton::Start, Released)]);
    app.update_with_delta(STEP)?;
    assert_eq!(app.world().resource::<FixedTime>().tick(), tick + 1);
    assert_eq!(position(&app), down);

    send(&mut app, [pad(GamepadButton::North, Pressed)]);
    app.step_fixed(STEP)?;
    check_device(&app, gamepad);
    assert_eq!(position(&app), start);
    assert!(app.world().resource::<Round>().elapsed.is_zero());
    // A held retry must not restart again when the keyboard takes over.
    send(&mut app, [key(KeyCode::KeyD, Pressed)]);
    app.step_fixed(STEP)?;
    check_device(&app, keyboard);
    assert_eq!(position(&app), right);
    send(
        &mut app,
        [
            pad(GamepadButton::North, Released),
            key(KeyCode::KeyD, Released),
        ],
    );
    app.step_fixed(STEP)?;
    assert_eq!(position(&app), right);
    assert_eq!(app.world().resource::<PilotInput>().movement, Vec2::ZERO);
    let mut settings = app.world().resource::<Settings>().clone();
    assert_eq!(settings.pause_bindings(), pilot_settings().pause_bindings());
    settings.reset_bindings();
    assert_eq!(
        settings.pause_bindings(),
        Settings::default().pause_bindings()
    );
    app.finish().map_err(|_| "could not retire input app")?;
    Ok(())
}
