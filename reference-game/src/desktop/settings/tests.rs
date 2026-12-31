mod recovery;
use std::{fs, time::Duration};

use nara::{
    core::Color,
    input::{
        ActionContext, ActionMap, ActionTransform, AxisDeadZone, AxisDirection, GamepadAxis,
        GamepadButton, InputBinding, InputDeviceKind, KeyCode, MouseButton,
    },
    render_wgpu::ScreenFadeSettings,
    tasks::block_on,
};

use super::*;
use crate::{audio::ARRIVAL_BUS, campaign::SaveSnapshot};

fn checkpoint_edits(edited: &Settings, saved: &Settings) -> SettingsSnapshot {
    let mut edits = Edits::default();
    edits.record(saved, edited, 1);
    SettingsSnapshot::checkpoint(edited, edits)
}

fn key_slot(action: ControlAction) -> BindingSlot {
    BindingSlot {
        action,
        device: BindDevice::Keyboard,
    }
}

fn pad_slot(action: ControlAction) -> BindingSlot {
    BindingSlot {
        action,
        device: BindDevice::Gamepad,
    }
}

fn primary_map(world: &World) -> &ActionMap {
    world
        .resource::<ActionMaps>()
        .get(InputSeatId::PRIMARY)
        .unwrap()
}

#[test]
fn settings_round_trip_writes_only_dirty_settings() {
    let directory = tempfile::tempdir().unwrap();
    let store = SaveStore::in_dir(directory.path());
    let progress = SaveSnapshot {
        sector_one_best_ms: Some(3_175),
        sector_two_best_ms: None,
    };
    let progress_receipt = store.save("progress", &progress).unwrap();
    let progress_key = SaveSlotKey::new("progress").unwrap();
    let settings_key = SaveSlotKey::new(SAVE_SLOT).unwrap();
    let observer = SaveStore::in_dir(directory.path());

    let mut world = World::new();
    install(&mut world, Some(store)).unwrap();
    save(&mut world).unwrap();
    assert!(
        block_on(observer.load_async::<SettingsSnapshot>(&settings_key))
            .unwrap()
            .revision
            .is_none()
    );
    {
        let mut settings = world.resource_mut::<Settings>();
        settings.master = 0.38;
        settings.sfx = 0.58;
        settings.muted = true;
        settings.borderless = true;
        settings.bloom = false;
        settings.shake = false;
        settings.rumble = false;
        settings.set_callsign("星の航路");
        settings
            .rebind(
                key_slot(ControlAction::Pause),
                InputBinding::Key(KeyCode::KeyP),
            )
            .unwrap();
        settings
            .rebind(
                pad_slot(ControlAction::Restart),
                InputBinding::GamepadButton(GamepadButton::North.code()),
            )
            .unwrap();
    }
    apply(&mut world).unwrap();
    let expected = world.resource::<Settings>().clone();
    save(&mut world).unwrap();
    flush_settings_save(&mut world);
    let revision = block_on(observer.load_async::<SettingsSnapshot>(&settings_key))
        .unwrap()
        .revision
        .unwrap();
    save(&mut world).unwrap();
    flush_settings_save(&mut world);
    assert_eq!(
        block_on(observer.load_async::<SettingsSnapshot>(&settings_key))
            .unwrap()
            .revision,
        Some(revision)
    );
    let loaded_progress = block_on(observer.load_async::<SaveSnapshot>(&progress_key)).unwrap();
    assert_eq!(loaded_progress.revision, Some(progress_receipt.revision));
    assert_eq!(loaded_progress.value, Some(progress));

    let mut reopened = World::new();
    let camera = reopened
        .spawn((
            super::super::world::ArenaCamera,
            super::super::world::arena_bloom(),
        ))
        .id();
    install(&mut reopened, Some(SaveStore::in_dir(directory.path()))).unwrap();
    let settings = reopened.resource::<Settings>();
    assert_eq!(settings, &expected);
    assert!(
        settings
            .prompt(InputDeviceKind::KeyboardMouse)
            .contains("P  Pause")
    );
    assert!(
        settings
            .prompt(InputDeviceKind::Gamepad(7))
            .contains("North  Retry")
    );
    assert!(reopened.get::<BloomSettings>(camera).is_none());
    assert!(primary_map(&reopened).bindings().iter().any(|binding| {
        binding.action.as_str() == "pause" && binding.input == InputBinding::Key(KeyCode::KeyP)
    }));
}

fn flush_settings_save(world: &mut World) {
    if let Some(mut slot) = world.get_resource_mut::<ManagedSaveSlot<SettingsSnapshot>>() {
        let _ = slot.flush_blocking();
    }
    if settle_save(world) {
        apply(world).unwrap();
    }
}

#[test]
fn failed_save_keeps_the_edit_pending_for_retry() {
    let directory = tempfile::tempdir().unwrap();
    let save_dir = directory.path().join("saves");
    let mut world = World::new();
    install(&mut world, Some(SaveStore::in_dir(&save_dir))).unwrap();
    world.resource_mut::<Settings>().master = 0.25;

    fs::write(&save_dir, []).unwrap();
    save(&mut world).unwrap();
    flush_settings_save(&mut world);
    assert_eq!(world.resource::<Settings>().master, 0.25);
    fs::remove_file(&save_dir).unwrap();

    save(&mut world).unwrap();
    flush_settings_save(&mut world);
    let mut reopened = World::new();
    install(&mut reopened, Some(SaveStore::in_dir(&save_dir))).unwrap();
    assert_eq!(reopened.resource::<Settings>().master, 0.25);
}

#[test]
fn settings_remain_unsaved_until_the_matching_operation_receipt() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("blocked");
    let mut world = World::new();
    world.insert_resource(RealTime::default());
    install(&mut world, Some(SaveStore::in_dir(&root))).unwrap();
    world.resource_mut::<Settings>().master = 0.25;
    fs::write(&root, []).unwrap();
    save(&mut world).unwrap();
    flush_settings_save(&mut world);
    assert!(
        world
            .resource::<ManagedSaveSlot<SettingsSnapshot>>()
            .last_receipt()
            .is_none()
    );
    assert_eq!(
        world.resource::<SettingsStorage>().saved,
        Settings::default()
    );
    assert_eq!(
        world
            .resource::<SettingsStorage>()
            .submitted
            .as_ref()
            .unwrap()
            .master,
        world.resource::<SettingsStorage>().dirty.master
    );
    assert_ne!(world.resource::<SettingsStorage>().dirty.master, 0);

    // Saving was requested for master only. Later live edits remain dirty after acknowledgement.
    world.resource_mut::<Settings>().sfx = 0.5;
    fs::remove_file(root).unwrap();
    world.resource_mut::<RealTime>().delta = Duration::from_secs(1);
    poll_save(&mut world).unwrap();
    flush_settings_save(&mut world);
    let slot = world.resource::<ManagedSaveSlot<SettingsSnapshot>>();
    assert!(slot.last_receipt().is_some());
    let persisted = slot.snapshot().unwrap().clone().into_settings();
    assert_eq!(persisted.master, 0.25);
    assert_eq!(persisted.sfx, 1.0);
    assert_eq!(world.resource::<Settings>().sfx, 0.5);
    assert_eq!(world.resource::<SettingsStorage>().saved, persisted);
    assert!(world.resource::<SettingsStorage>().submitted.is_none());
}

#[test]
fn rebind_uses_primary_slot_swap_and_rebuilds_fallbacks() {
    use ControlAction::{Down, Left, Pause, Restart, Up};

    let mut settings = Settings::default();
    let up = key_slot(Up);
    let down = key_slot(Down);
    assert_eq!(
        settings.pause_bindings(),
        [
            InputBinding::Key(KeyCode::Escape),
            InputBinding::GamepadButton(GamepadButton::Start.code()),
        ],
    );
    let key_s = settings.binding(down);
    let key_w = settings.binding(up);
    settings.rebind(up, key_s).unwrap();
    assert_eq!(settings.binding(up), key_s);
    assert_eq!(settings.binding(down), key_w);

    let pause = key_slot(Pause);
    assert!(settings.rebind(pause, key_s).is_err());
    assert_eq!(settings.binding(up), key_s);
    assert_eq!(settings.binding(pause), InputBinding::Key(KeyCode::Escape));
    settings
        .rebind(pause, InputBinding::Key(KeyCode::KeyP))
        .unwrap();
    settings.rebind(pause, key_s).unwrap();
    assert_eq!(settings.binding(pause), key_s);
    assert_eq!(settings.binding(up), InputBinding::Key(KeyCode::KeyP));
    settings.rebind(up, key_s).unwrap();

    let west = settings.binding(pad_slot(Restart));
    let dpad_left = settings.binding(pad_slot(Left));
    settings.rebind(pad_slot(Left), west).unwrap();
    assert_eq!(settings.binding(pad_slot(Restart)), dpad_left);
    assert_eq!(settings.binding(down), key_w);

    let defaults = Settings::default().action_map().unwrap();
    assert!(defaults.bindings().iter().any(|binding| {
        binding.action.as_str() == "restart" && binding.input == InputBinding::Key(KeyCode::Enter)
    }));
    let arrow_down = InputBinding::Key(KeyCode::ArrowDown);
    let enter = InputBinding::Key(KeyCode::Enter);
    settings.rebind(up, arrow_down).unwrap();
    let map = settings.action_map().unwrap();
    let binding_for = |input| {
        // Navigation deliberately shares the arrows, Enter and left stick.
        let indices = map
            .binding_indices_for_input(input)
            .filter(|&i| map.bindings()[i].context == ActionContext::gameplay())
            .collect::<Vec<_>>();
        assert_eq!(indices.len(), 1);
        map.binding_at(indices[0]).unwrap()
    };
    let arrow = binding_for(arrow_down);
    assert_eq!(arrow.action.as_str(), "move.y");
    assert_eq!(
        arrow.transform,
        ActionTransform::AxisButton {
            direction: AxisDirection::Positive,
        },
    );
    assert_eq!(binding_for(enter).action.as_str(), "restart");
    let stick_y = binding_for(InputBinding::GamepadAxis(GamepadAxis::LeftStickY.code()));
    assert_eq!(stick_y.action.as_str(), "move.y");
    assert_eq!(
        stick_y.transform,
        ActionTransform::Axis {
            dead_zone: AxisDeadZone::NONE,
            inverted: false,
        },
    );

    settings.reset_bindings();
    assert_eq!(settings, Settings::default());
}

#[test]
fn rejected_captures_keep_prior_edits() {
    use ControlAction::{Pause, Up};

    let mut settings = Settings::default();
    settings
        .rebind(key_slot(Up), InputBinding::Key(KeyCode::KeyJ))
        .unwrap();
    settings.sfx = 0.7;
    let prior = settings.clone();
    for (slot, input) in [
        (key_slot(Up), InputBinding::Mouse(MouseButton::Left)),
        (
            key_slot(Up),
            InputBinding::GamepadButton(GamepadButton::North.code()),
        ),
        (key_slot(Up), InputBinding::Key(KeyCode::Escape)),
        (
            pad_slot(Up),
            InputBinding::GamepadButton(GamepadButton::East.code()),
        ),
        (pad_slot(Up), InputBinding::GamepadButton(u16::MAX)),
        (
            pad_slot(Up),
            InputBinding::GamepadAxis(GamepadAxis::LeftStickY.code()),
        ),
        (key_slot(Pause), InputBinding::Key(KeyCode::Tab)),
        (key_slot(Pause), InputBinding::Key(KeyCode::ArrowUp)),
        (key_slot(Pause), InputBinding::Key(KeyCode::Enter)),
        (key_slot(Pause), InputBinding::Key(KeyCode::NumpadEnter)),
        (key_slot(Pause), InputBinding::Key(KeyCode::Space)),
        (
            pad_slot(Pause),
            InputBinding::GamepadButton(GamepadButton::DPadLeft.code()),
        ),
        (
            pad_slot(Pause),
            InputBinding::GamepadButton(GamepadButton::South.code()),
        ),
    ] {
        assert!(settings.rebind(slot, input).is_err());
        assert_eq!(settings, prior);
    }
}

#[test]
fn apply_updates_live_controls_and_preserves_action_map_contexts() {
    let mut world = World::new();
    let arrival = AudioBusId::new(ARRIVAL_BUS);
    let mut mixer = AudioMixer::mock().unwrap();
    mixer.add_bus(arrival.clone()).unwrap();
    world.insert_resource(mixer);
    world.init_resource::<Messages<GamepadRumble>>();
    let primary_window = world.spawn(Window::default()).id();
    let other_window = world
        .spawn(Window::default().with_id(WindowId::new(2)))
        .id();
    let mut shake_state = CameraShakeState::default();
    shake_state.add_trauma(0.8);
    let shake = world.spawn((CameraShake::default(), shake_state)).id();
    let fade = ScreenFadeSettings {
        enabled: true,
        color: Color::BLACK,
        alpha: 0.5,
    };
    let camera = world.spawn((super::super::world::ArenaCamera, fade)).id();
    install(&mut world, None).unwrap();

    let gameplay = ActionContext::gameplay();
    let other_seat = InputSeatId::new(9);
    {
        let mut maps = world.resource_mut::<ActionMaps>();
        maps.get_mut(InputSeatId::PRIMARY)
            .unwrap()
            .disable_context(&gameplay)
            .unwrap();
        maps.insert(other_seat, ActionMap::default()).unwrap();
    }
    let prior = primary_map(&world).bindings_handle();
    let other_map = world
        .resource::<ActionMaps>()
        .get(other_seat)
        .unwrap()
        .bindings_handle();
    let mut rumble = world.resource::<Messages<GamepadRumble>>().get_cursor();
    {
        let mut settings = world.resource_mut::<Settings>();
        settings.master = 0.55;
        settings.sfx = 0.25;
        settings.muted = true;
        settings.borderless = true;
        settings.bloom = false;
        settings.shake = false;
        settings.rumble = false;
    }
    apply(&mut world).unwrap();
    assert!(
        primary_map(&world)
            .bindings_handle()
            .shares_owner_with(&prior)
    );
    let mixer = world.resource::<AudioMixer>();
    let master = mixer.bus_settings(&AudioBusId::MASTER).unwrap();
    assert_eq!(master.volume, 0.55);
    assert!(master.muted);
    assert_eq!(mixer.bus_settings(&AudioBusId::SFX).unwrap().volume, 0.25);
    assert_eq!(mixer.bus_settings(&arrival).unwrap().volume, 0.25);
    assert_eq!(
        world.get::<Window>(primary_window).unwrap().mode,
        WindowMode::BorderlessFullscreen,
    );
    assert_eq!(
        world.get::<Window>(other_window).unwrap().mode,
        WindowMode::Windowed,
    );
    assert_eq!(world.get::<BloomSettings>(camera), None);
    assert_eq!(world.get::<ScreenFadeSettings>(camera), Some(&fade));
    assert_eq!(world.get::<CameraShakeState>(shake).unwrap().trauma(), 0.0);
    assert!(
        rumble
            .read(world.resource::<Messages<GamepadRumble>>())
            .copied()
            .eq([GamepadRumble::Stop { gamepad: None }])
    );

    let mut settings = world.resource_mut::<Settings>();
    settings.master = f32::NAN;
    settings.bloom = true;
    settings
        .rebind(
            key_slot(ControlAction::Up),
            InputBinding::Key(KeyCode::KeyJ),
        )
        .unwrap();
    apply(&mut world).unwrap();
    assert!(
        !primary_map(&world)
            .bindings_handle()
            .shares_owner_with(&prior)
    );
    assert!(!primary_map(&world).is_context_enabled(&gameplay));
    assert!(
        world
            .resource::<ActionMaps>()
            .get(other_seat)
            .unwrap()
            .bindings_handle()
            .shares_owner_with(&other_map)
    );
    assert_eq!(world.resource::<Settings>().master, 0.55);
    assert_eq!(
        world.get::<BloomSettings>(camera).copied(),
        Some(super::super::world::arena_bloom()),
    );
    assert_eq!(
        rumble
            .read(world.resource::<Messages<GamepadRumble>>())
            .count(),
        0
    );
}

#[test]
fn desktop_settings_reapplies_pending_edits_to_a_concurrent_save() {
    use nara::save::MemorySaveBackend;

    let backend = MemorySaveBackend::default();
    let store = SaveStore::with_backend(backend.clone());
    let remote_store = SaveStore::with_backend(backend);
    remote_store
        .save(SAVE_SLOT, &SettingsSnapshot::from(&Settings::default()))
        .unwrap();
    let config = save_config().unwrap();
    let mut slot = ManagedSaveSlot::with_store_blocking(config, store);
    let saved = slot.snapshot().unwrap().clone().into_settings();
    let mut edited = saved.clone();
    edited.master = 0.25;
    let keyboard_slot = key_slot(ControlAction::Up);
    let keyboard_binding = InputBinding::Key(KeyCode::KeyJ);
    edited.rebind(keyboard_slot, keyboard_binding).unwrap();

    let mut remote = Settings {
        master: 0.75,
        quality: RenderQualityTier::Ultra,
        sfx: 0.5,
        muted: true,
        ..saved.clone()
    };
    let gamepad_slot = pad_slot(ControlAction::Restart);
    let gamepad_binding = InputBinding::GamepadButton(GamepadButton::North.code());
    remote.rebind(gamepad_slot, gamepad_binding).unwrap();
    let remote_commit = remote_store
        .save(SAVE_SLOT, &SettingsSnapshot::from(&remote))
        .unwrap();

    slot.checkpoint_blocking(checkpoint_edits(&edited, &saved))
        .unwrap();
    let edited = slot.snapshot().unwrap().clone().into_settings();
    assert_eq!(edited.master, 0.25);
    assert_eq!(edited.quality, RenderQualityTier::Ultra);
    assert_eq!(edited.sfx, 0.5);
    assert!(edited.muted);
    assert_eq!(edited.binding(keyboard_slot), keyboard_binding);
    assert_eq!(edited.binding(gamepad_slot), gamepad_binding);
    let loaded = remote_store
        .load_with_backup::<SettingsSnapshot>(SAVE_SLOT)
        .unwrap();
    assert_eq!(
        loaded.revision.unwrap().revision,
        remote_commit.revision.revision + 1
    );
    assert_eq!(loaded.value.into_settings(), edited);
    assert_eq!(
        slot.last_receipt().unwrap().revision,
        loaded.revision.unwrap()
    );
}

#[test]
fn migrates_original_nsav_with_south_and_swapped_movement() {
    use nara::save::{MemorySaveBackend, SaveOperationId};
    // Frozen from the unmodified v1 SettingsSnapshot with SaveStore::encode_snapshot.
    const V1: &[u8] = &[
        78, 83, 65, 86, 1, 0, 1, 0, 0, 0, 0, 0, 65, 0, 0, 0, 231, 219, 128, 95, 251, 57, 229, 150,
        242, 80, 238, 115, 30, 218, 12, 173, 20, 136, 204, 59, 253, 70, 200, 251, 48, 163, 151,
        233, 118, 163, 183, 215, 54, 83, 238, 78, 129, 228, 245, 240, 2, 227, 160, 25, 225, 219,
        133, 175, 0, 0, 32, 63, 0, 0, 128, 63, 0, 0, 1, 1, 0, 6, 78, 79, 86, 65, 45, 55, 31, 75,
        101, 121, 83, 32, 75, 101, 121, 87, 32, 75, 101, 121, 65, 32, 75, 101, 121, 68, 32, 75,
        101, 121, 82, 32, 69, 115, 99, 97, 112, 101, 12, 13, 0, 14, 0, 15, 0, 16, 0, 0, 0, 9, 0,
    ];
    let backend = MemorySaveBackend::default();
    let store = SaveStore::with_backend(backend.clone());
    let key = SaveSlotKey::new(SAVE_SLOT).unwrap();
    block_on(store.import_typed_async::<snapshot::SettingsSnapshotV1>(
        &key,
        None,
        SaveOperationId(113),
        V1.to_vec(),
    ))
    .unwrap();
    let slot = ManagedSaveSlot::with_store_blocking(save_config().unwrap(), store);
    assert!(matches!(slot.status(), SaveSlotStatus::Ready));
    let loaded = slot.snapshot().unwrap().clone().into_settings();
    assert_eq!(loaded.callsign, "NOVA-7");
    assert_eq!(loaded.quality, RenderQualityTier::High);
    assert_eq!(loaded.master, 0.625);
    assert!(!loaded.rumble && !loaded.reduce_motion);
    assert_eq!(loaded.rumble_intensity, 1.);
    assert_eq!(loaded.confirm_convention, ConfirmConvention::SouthConfirm);
    assert_eq!(
        loaded.binding(key_slot(ControlAction::Up)),
        InputBinding::Key(KeyCode::KeyS)
    );
    assert_eq!(
        loaded.binding(key_slot(ControlAction::Down)),
        InputBinding::Key(KeyCode::KeyW)
    );
    assert_eq!(
        loaded.binding(pad_slot(ControlAction::Restart)),
        InputBinding::GamepadButton(GamepadButton::South.code())
    );
    let saved = SaveStore::with_backend(backend)
        .load::<SettingsSnapshot>(SAVE_SLOT)
        .unwrap();
    assert_eq!(saved.into_settings(), loaded);
}

#[test]
fn damaged_entry_keeps_sparse_swap_and_accessibility_settings() {
    let mut edited = Settings {
        reduce_motion: true,
        rumble_intensity: 0.35,
        confirm_convention: ConfirmConvention::EastConfirm,
        ..Default::default()
    };
    edited
        .rebind(
            key_slot(ControlAction::Left),
            InputBinding::Key(KeyCode::KeyD),
        )
        .unwrap();
    edited
        .rebind(
            pad_slot(ControlAction::Restart),
            InputBinding::GamepadButton(GamepadButton::North.code()),
        )
        .unwrap();
    let corrupt = SettingsSnapshot::from(&edited).with_invalid_override();
    let recovered = round_trip_typed_snapshot(&corrupt).unwrap().into_settings();
    assert_eq!(recovered, edited);
    let mut remote = Settings::default();
    remote
        .rebind(
            key_slot(ControlAction::Right),
            InputBinding::Key(KeyCode::KeyF),
        )
        .unwrap();
    let checkpoint = checkpoint_edits(&edited, &Settings::default());
    assert_eq!(
        SettingsSnapshot::merge(&checkpoint, &SettingsSnapshot::from(&remote)).into_settings(),
        edited
    );
}

#[test]
fn applying_in_frame_intent_retires_old_restart_before_gameplay_reads_it() {
    use nara::{
        app::{FrameIntent, FrameIntentSet},
        ecs::schedule::IntoScheduleConfigs,
        input::{ButtonTransitionPhase, InputEdge, InputEdgeKind, InputPlugin, InputWindowId},
        prelude::App,
    };
    let mut app = App::new();
    app.add_plugin(InputPlugin).unwrap();
    let world = app.world_mut().unwrap();
    install(world, None).unwrap();
    world.write_message(InputEdge::new(
        InputWindowId::PRIMARY,
        InputSeatId::PRIMARY,
        InputEdgeKind::Key {
            key: KeyCode::KeyR,
            phase: ButtonTransitionPhase::Pressed,
        },
    ));
    app.add_systems(
        FrameIntent,
        (|world: &mut World| {
            assert!(world.resource::<ActionState>().just_pressed("restart"));
            let revision = world
                .resource::<ActionMaps>()
                .evaluator()
                .revision(InputSeatId::PRIMARY);
            world
                .resource_mut::<Settings>()
                .rebind(
                    key_slot(ControlAction::Restart),
                    InputBinding::Key(KeyCode::KeyJ),
                )
                .unwrap();
            apply(world).unwrap();
            let actions = world.resource::<ActionState>();
            assert!(!actions.just_pressed("restart") && !actions.pressed("restart"));
            assert!(
                world
                    .resource::<ActionMaps>()
                    .evaluator()
                    .revision(InputSeatId::PRIMARY)
                    > revision
            );
            assert_eq!(
                Prompts::from_world(world)
                    .unwrap()
                    .binding_label(key_slot(ControlAction::Restart)),
                "J"
            );
        })
        .in_set(FrameIntentSet::Collect),
    )
    .unwrap();
    app.update_with_delta(Duration::ZERO).unwrap();
}

#[test]
fn quality_round_trips_independently_of_confirm_and_merges_live_edits() {
    for quality in RenderQualityTier::ALL {
        for confirm_convention in [
            ConfirmConvention::SouthConfirm,
            ConfirmConvention::EastConfirm,
        ] {
            let settings = Settings {
                quality,
                confirm_convention,
                ..Default::default()
            };
            let directory = tempfile::tempdir().unwrap();
            let store = SaveStore::in_dir(directory.path());
            store
                .save(SAVE_SLOT, &SettingsSnapshot::from(&settings))
                .unwrap();
            let mut world = World::new();
            install(&mut world, Some(store)).unwrap();
            assert_eq!(*world.resource::<Settings>(), settings);
            assert_eq!(*world.resource::<RenderQualityTier>(), quality);
        }
    }
    let baseline = Settings::default();
    let edited = Settings {
        quality: RenderQualityTier::Low,
        ..baseline.clone()
    };
    let remote = Settings {
        quality: RenderQualityTier::Medium,
        muted: true,
        ..baseline.clone()
    };
    let merged = SettingsSnapshot::merge(
        &checkpoint_edits(&edited, &baseline),
        &SettingsSnapshot::from(&remote),
    )
    .into_settings();
    assert!(merged.muted);
    assert_eq!(merged.quality, edited.quality);
}

#[test]
fn quality_budgets_arena_shadows_independently_of_bloom() {
    use crate::arena::{Actor, SceneActor};
    use nara::{prelude::Visibility, render2d::lighting::LightShadow2d};
    let mut world = World::new();
    let camera = world.spawn(super::super::world::ArenaCamera).id();
    for role in [Actor::Pilot, Actor::Gate, Actor::Cell(0), Actor::Drone(0)] {
        world.spawn((
            SceneActor {
                role,
                rotation: 0.,
                visibility: Visibility::Inherited,
            },
            LightShadow2d::default(),
        ));
    }
    install(&mut world, None).unwrap();
    for bloom in [true, false] {
        for (count, tier) in RenderQualityTier::ALL.into_iter().enumerate() {
            let mut settings = world.resource_mut::<Settings>();
            settings.quality = tier;
            settings.bloom = bloom;
            apply(&mut world).unwrap();
            assert_eq!(world.get::<BloomSettings>(camera).is_some(), bloom);
            assert_eq!(
                world
                    .query::<&LightShadow2d>()
                    .iter(&world)
                    .filter(|s| s.casts_shadows)
                    .count(),
                count
            );
        }
    }
}

#[test]
fn verified_identical_checkpoint_releases_only_the_submitted_edits() {
    let directory = tempfile::tempdir().unwrap();
    let store = SaveStore::in_dir(directory.path());
    store
        .save(SAVE_SLOT, &SettingsSnapshot::from(&Settings::default()))
        .unwrap();
    let mut world = World::new();
    install(&mut world, Some(store)).unwrap();
    world.resource_mut::<Settings>().quality = RenderQualityTier::Low;
    apply(&mut world).unwrap();
    world.resource_mut::<Settings>().quality = RenderQualityTier::High;
    save(&mut world).unwrap();
    world.resource_mut::<Settings>().muted = true;
    flush_settings_save(&mut world);
    let storage = world.resource::<SettingsStorage>();
    assert_eq!(storage.dirty.quality, 0);
    assert_ne!(storage.dirty.muted, 0);
    assert!(storage.submitted.is_none());
    assert!(
        world
            .resource::<ManagedSaveSlot<SettingsSnapshot>>()
            .last_receipt()
            .is_none()
    );
}
