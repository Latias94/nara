use super::*;
use crate::{
    presentation::hud,
    simulation::{self, command_context},
};
use nara::{
    ecs::schedule::IntoScheduleConfigs,
    input::*,
    ui::core::{ActiveInputDevice, InputEvent, SeatId},
};
const STEP: Duration = FixedTime::DEFAULT_TIMESTEP;
const SEAT: InputSeatId = InputSeatId::PRIMARY;
const WINDOW: InputWindowId = InputWindowId::PRIMARY;

fn send(app: &mut App, kind: InputEdgeKind) {
    app.world_mut()
        .unwrap()
        .write_message(InputEdge::new(WINDOW, SEAT, kind))
        .unwrap();
}
fn button(app: &mut App, button: GamepadButton) {
    for phase in [Pressed, Released] {
        send(
            app,
            InputEdgeKind::Gamepad {
                gamepad: 1,
                kind: GamepadInputKind::Button { button, phase },
            },
        );
    }
}
fn step(app: &mut App, exact: bool) {
    if exact {
        app.step_fixed(STEP).unwrap();
    } else {
        app.update_with_delta(STEP).unwrap();
    }
}

// The headless host prepares the same mounted documents without GPU submission.
fn prepare(app: &mut App) {
    app.update_with_delta(Duration::ZERO).unwrap();
    let world = app.world_mut().unwrap();
    let ids = world.resource::<VaultUi>();
    let mounts = [(ids.terminal, 320., 160.), (ids.hud.unwrap(), 1120., 720.)];
    let mut ui = world.non_send_mut::<Ui>();
    for (id, w, h) in mounts {
        ui.document_mut(id)
            .unwrap()
            .prepare_for_inspection(w, h, 1.0)
            .unwrap();
    }
}
fn confirm(mut frame: ResMut<InputFrame>, mut ui: nara::ecs::NonSendMut<Ui>, mounts: Res<VaultUi>) {
    for i in 0..frame.edges().len() {
        if frame.navigation_sample(i) != Some(NavigationSample::Button(NavigationAction::Confirm))
            || frame.is_consumed(i)
        {
            continue;
        }
        let seat = SeatId(SEAT.get());
        let focused: Vec<_> = [mounts.terminal, mounts.hud.unwrap()]
            .into_iter()
            .filter(|&id| {
                ui.document(id)
                    .unwrap()
                    .tree()
                    .focused_for_seat(seat)
                    .is_some()
            })
            .collect();
        assert_eq!(focused.len(), 1);
        let id = focused[0];
        let mut doc = ui.document_mut(id).unwrap();
        let node = doc.tree().focused_for_seat(seat).unwrap();
        assert_eq!(
            doc.tree().key(node),
            Some(if id == mounts.terminal {
                TERMINAL_BUTTON
            } else {
                "resume"
            })
        );
        doc.dispatch(InputEvent::Confirm {
            device: ActiveInputDevice::Gamepad,
            seat,
        });
        frame.consume_by(i, InputConsumptionOwner::Ui);
    }
}
#[test]
fn modal_resume_restores_world_focus_and_confirm_never_jumps() -> GameResult<()> {
    for exact in [false, true] {
        let mut app = simulation::headless_app(&crate::test_support::cooked_room()?)?;
        hud::install(&mut app, RenderTarget::PrimaryWindow)?;
        let dispatch = || {
            confirm
                .after(InputSet::CaptureInput)
                .before(InputSet::RouteUi)
                .after(hud::sync_focus)
        };
        app.add_systems(First, dispatch())?.add_systems(
            nara::app::FrameIntent,
            dispatch().in_set(nara::app::FrameIntentSet::Prepare),
        )?;
        app.world_mut()?.resource_mut::<Run>().phase = Phase::ChargeGate;
        prepare(&mut app);
        step(&mut app, exact);
        button(&mut app, GamepadButton::Start);
        step(&mut app, exact);
        assert!(app.world().resource::<Run>().paused);
        prepare(&mut app);
        button(&mut app, GamepadButton::West);
        button(&mut app, GamepadButton::RightTrigger);
        button(&mut app, GamepadButton::DPadUp);
        step(&mut app, exact);
        let run = app.world().resource::<Run>();
        assert!(run.paused && run.phase == Phase::ChargeGate);
        assert!(!leaked(app.world().resource()));
        for expected in [simulation::RESUME, simulation::TERMINAL] {
            button(&mut app, GamepadButton::South);
            let mut starts = 0;
            for _ in 0..3 {
                step(&mut app, exact);
                let fixed = app.world().resource::<FixedActionState>();
                assert!(!leaked(fixed), "{:?}", fixed.snapshot());
                starts += usize::from(fixed.just_pressed_in(&command_context(), expected));
            }
            assert_eq!(starts, 1, "{expected} exact={exact}");
            let run = app.world().resource::<Run>();
            assert!(!run.paused && run.grounded && !run.running);
            assert_eq!(
                run.phase,
                if expected == simulation::RESUME {
                    Phase::ChargeGate
                } else {
                    Phase::Escape
                }
            );
            prepare(&mut app);
        }
        button(&mut app, GamepadButton::Start);
        step(&mut app, exact);
        prepare(&mut app);
        step(&mut app, exact);
        button(&mut app, GamepadButton::North);
        step(&mut app, exact);
        let run = app.world().resource::<Run>();
        assert!(!run.paused && run.phase == Phase::FindCell);
    }
    Ok(())
}

fn touch(app: &mut App, id: u64, phase: TouchPhase, x: f32, y: f32) {
    send(
        app,
        InputEdgeKind::Touch {
            id,
            phase,
            position: Vec2::new(x, y),
            force: None,
        },
    );
}
fn owner(app: &App, id: u64) -> Option<TouchOwner> {
    app.world().resource::<VirtualControls>().owner(TouchKey {
        window: WINDOW,
        seat: SEAT,
        id,
    })
}
fn record(app: &mut App, samples: &mut Vec<RecordedActions>) {
    step(app, false);
    let actions = app.world().resource::<FixedActionState>().snapshot();
    actions.validate().unwrap();
    samples.push(actions);
}
#[test]
fn mounted_virtual_contacts_cancel_resize_retirement_and_silent_fixed_replay() -> GameResult<()> {
    use TouchPhase::*;
    let mut app = simulation::headless_app(&crate::test_support::cooked_room()?)?;
    hud::install(&mut app, RenderTarget::PrimaryWindow)?;
    prepare(&mut app);
    let mut samples = vec![];
    touch(&mut app, 101, Started, 170., 630.);
    touch(&mut app, 102, Started, 1030., 630.);
    record(&mut app, &mut samples);
    assert_eq!(
        owner(&app, 101),
        Some(TouchOwner::VirtualControl(VirtualControlId(1)))
    );
    assert_eq!(
        owner(&app, 102),
        Some(TouchOwner::VirtualControl(VirtualControlId(2)))
    );
    let fixed = app.world().resource::<FixedActionState>();
    assert!(fixed.axis_2d(simulation::SCREEN_MOVE).x > 0.5 && fixed.just_pressed(simulation::FIRE));
    touch(&mut app, 102, Cancelled, 1030., 630.);
    record(&mut app, &mut samples);
    let fixed = app.world().resource::<FixedActionState>();
    assert!(!fixed.button(simulation::FIRE) && fixed.axis_2d(simulation::SCREEN_MOVE).x > 0.5);
    assert!(owner(&app, 102).is_none() && owner(&app, 101).is_some());
    send(
        &mut app,
        InputEdgeKind::Window(InputWindowEvent::Resized {
            logical_size: Vec2::new(1100., 720.),
        }),
    );
    record(&mut app, &mut samples);
    assert_eq!(
        app.world()
            .resource::<FixedActionState>()
            .axis_2d(simulation::SCREEN_MOVE),
        Vec2::ZERO
    );
    let token =
        app.world_mut()?
            .resource_mut::<ActionMaps>()
            .push_context(InputContextLayer::new(
                ActionContext::navigation(),
                300,
                ModalPolicy::BlockLower,
            ))?;
    touch(&mut app, 105, Started, 1030., 630.);
    record(&mut app, &mut samples);
    assert!(!leaked(app.world().resource()));
    app.world_mut()?
        .resource_mut::<ActionMaps>()
        .pop_context(token);
    send(
        &mut app,
        InputEdgeKind::Window(InputWindowEvent::SurfaceRetired),
    );
    touch(&mut app, 101, Moved, 170., 630.);
    touch(&mut app, 105, Ended, 1030., 630.);
    record(&mut app, &mut samples);
    assert!(!leaked(app.world().resource()));
    let mut replay = App::new();
    replay
        .add_plugin(InputPlugin)?
        .insert_resource(simulation::vault_maps()?)?
        .add_systems(FixedUpdate, |mut mixer: ResMut<HapticsMixer>| {
            mixer.submit(HapticCommand::Play(HapticRequest {
                target: HapticTarget::Seat(SEAT),
                source: HapticSourceId(1),
                priority: 1,
                strong: 1.,
                weak: 1.,
                duration: STEP,
            }));
        })?;
    replay
        .world_mut()?
        .resource_mut::<HapticsMixer>()
        .route_device(1, 1, SEAT, HapticCapability::Available);
    for (i, actions) in samples.into_iter().enumerate() {
        replay.insert_resource(FixedInputOverride::new(i as u64 + 1, actions.clone())?)?;
        step(&mut replay, true);
        assert_eq!(
            replay.world().resource::<FixedActionState>().snapshot(),
            actions
        );
        let haptics = replay.world().resource::<HapticsMixer>();
        assert!(haptics.frame_suppressed() && haptics.submissions().is_empty());
    }
    Ok(())
}

#[test]
fn gameplay_pad_and_ui_commands_survive_modal_capture() -> GameResult<()> {
    for exact in [false, true] {
        let mut app = App::new();
        app.add_plugin(InputPlugin)?
            .insert_resource(simulation::vault_maps()?)?;
        send(
            &mut app,
            InputEdgeKind::Gamepad {
                gamepad: 1,
                kind: GamepadInputKind::Axis {
                    axis: GamepadAxis::LeftStickX,
                    value: AxisValue::new(1.)?,
                },
            },
        );
        step(&mut app, exact);
        assert!(
            app.world()
                .resource::<FixedActionState>()
                .axis_2d(simulation::MOVE)
                .x
                > 0.9
        );
        send(
            &mut app,
            InputEdgeKind::Gamepad {
                gamepad: 1,
                kind: GamepadInputKind::Axis {
                    axis: GamepadAxis::LeftStickX,
                    value: AxisValue::ZERO,
                },
            },
        );
        send(
            &mut app,
            InputEdgeKind::Gamepad {
                gamepad: 1,
                kind: GamepadInputKind::Button {
                    button: GamepadButton::DPadUp,
                    phase: Pressed,
                },
            },
        );
        step(&mut app, exact);
        assert_eq!(
            app.world()
                .resource::<FixedActionState>()
                .axis_2d(simulation::MOVE),
            Vec2::Y
        );
        for (key, action) in [
            (GamepadButton::South, "jump"),
            (GamepadButton::RightTrigger, "fire"),
            (GamepadButton::RightShoulder, "fire"),
        ] {
            button(&mut app, key);
            step(&mut app, exact);
            assert!(
                app.world()
                    .resource::<FixedActionState>()
                    .just_pressed(action)
            );
        }
        app.world_mut()?
            .resource_mut::<ActionMaps>()
            .push_context(InputContextLayer::new(
                ActionContext::navigation(),
                300,
                ModalPolicy::BlockLower,
            ))?;
        for (key, action) in [
            (GamepadButton::Start, simulation::PAUSE),
            (GamepadButton::North, simulation::RESTART),
        ] {
            button(&mut app, key);
            button(&mut app, GamepadButton::South);
            button(&mut app, GamepadButton::RightShoulder);
            step(&mut app, exact);
            let fixed = app.world().resource::<FixedActionState>();
            assert!(fixed.just_pressed_in(&command_context(), action));
            assert!(!fixed.just_pressed("jump") && !fixed.just_pressed("fire"));
            assert_eq!(fixed.axis_2d(simulation::MOVE), Vec2::ZERO);
        }
    }
    Ok(())
}

#[test]
fn resume_tick_rejects_west_start_and_f_resume() -> GameResult<()> {
    for exact in [false, true] {
        for pad in [false, true] {
            let mut app = simulation::headless_app(&crate::test_support::cooked_room()?)?;
            hud::install(&mut app, RenderTarget::PrimaryWindow)?;
            {
                let mut run = app.world_mut()?.resource_mut::<Run>();
                run.phase = Phase::ChargeGate;
                run.paused = true;
            }
            prepare(&mut app);
            step(&mut app, exact);
            if pad {
                button(&mut app, GamepadButton::West);
                button(&mut app, GamepadButton::Start);
            } else {
                for phase in [Pressed, Released] {
                    send(
                        &mut app,
                        InputEdgeKind::Key {
                            key: KeyCode::KeyF,
                            phase,
                        },
                    );
                }
                app.world_mut()?.resource_mut::<ActionState>().pulse(
                    VirtualActionPulse::new(SEAT, ActionId::new(simulation::RESUME)?)
                        .with_context(command_context()),
                );
            }
            step(&mut app, exact);
            assert!(
                !app.world()
                    .resource::<FixedActionState>()
                    .just_pressed(simulation::TERMINAL)
            );
            step(&mut app, exact);
            let run = app.world().resource::<Run>();
            assert!(!run.paused && run.phase == Phase::ChargeGate);
        }
    }
    Ok(())
}

#[test]
fn paused_tick_rejects_terminal_even_if_a_command_bypasses_physical_bindings() -> GameResult<()> {
    let mut app = simulation::headless_app(&crate::test_support::cooked_room()?)?;
    step(&mut app, true);
    let world = app.world_mut()?;
    {
        let mut run = world.resource_mut::<Run>();
        run.phase = Phase::ChargeGate;
        run.paused = true;
    }
    for action in [simulation::TERMINAL, simulation::RESUME] {
        world.resource_mut::<ActionState>().pulse(
            VirtualActionPulse::new(SEAT, ActionId::new(action)?).with_context(command_context()),
        );
    }
    step(&mut app, true);
    let fixed = app.world().resource::<FixedActionState>();
    assert!(fixed.just_pressed_in(&command_context(), simulation::TERMINAL));
    let run = app.world().resource::<Run>();
    assert!(!run.paused && run.phase == Phase::ChargeGate);
    Ok(())
}
