use super::*;
use crate::{ActionMapBuilder, AxisDirection, KeyCode, MouseAxis, MouseButton, VirtualActionPulse};

#[cfg(feature = "replay")]
#[test]
fn replay_reset_expires_even_when_the_live_arc_is_reused() {
    use crate::replay::{FixedInputReplayPlugin, ReplayObservation};
    let mut app = nara_app::App::new();
    app.add_plugins((crate::InputPlugin, FixedInputReplayPlugin))
        .unwrap();
    let observe = |_: &nara_ecs::World| Ok(ReplayObservation::digest_only([0; 32]));
    app.world_mut()
        .unwrap()
        .resource_mut::<FixedInputReplay>()
        .start_recording(observe);
    app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    app.world_mut().unwrap().resource_scope(
        |world, mut replay: nara_ecs::Mut<FixedInputReplay>| {
            let log = replay.finish_recording().unwrap();
            replay.start_playback(log, observe).unwrap();
            replay.stop(&mut world.resource_mut::<FixedActionState>());
        },
    );
    app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    let fixed = app.world().resource::<FixedActionState>();
    let first = fixed.live_snapshot.clone();
    assert!(fixed.buffer_reset().all);
    app.step_fixed(FixedTime::DEFAULT_TIMESTEP).unwrap();
    let fixed = app.world().resource::<FixedActionState>();
    assert!(first.ptr_eq(&fixed.live_snapshot));
    assert!(!fixed.buffer_reset().all);
}

#[test]
fn reset_exposes_recorded_seats_without_global_clear() {
    let seats = [InputSeatId::PRIMARY];
    let mut fixed = FixedActionState::default();
    fixed.restore(
        &RecordedActions::default()
            .with_buffer_discards(seats)
            .unwrap(),
    );
    assert_eq!(
        fixed.buffer_reset(),
        FixedBufferReset {
            all: false,
            seats: &seats
        }
    );
}

#[test]
fn gameplay_builder_builds_from_owned_and_chained_receivers() -> Result<(), Box<dyn Error>> {
    let map = ActionMapBuilder::gameplay()
        .wasd("move")?
        .bind_key("jump", KeyCode::Space)?
        .bind_mouse("fire", MouseButton::Left)?
        .bind_mouse_motion("aim", MouseAxis::X)?
        .bind_mouse_wheel("zoom", MouseAxis::Y)?
        .bind_key_axis("throttle", KeyCode::ArrowUp, AxisDirection::Positive)?
        .build()?;
    let mut maps = ActionMaps::default();
    assert!(maps.set_primary(map)?.is_some());
    let bindings = maps.primary().unwrap().definition().bindings();
    for action in ["move", "jump", "fire", "aim", "zoom", "throttle"] {
        assert!(
            bindings
                .iter()
                .any(|binding| binding.action.as_str() == action)
        );
    }
    assert!(maps.primary_mut().is_some());
    let owned = ActionMapBuilder::gameplay();
    assert!(owned.build()?.definition().bindings().is_empty());
    assert_eq!(ActionValue::pressed().as_bool(), Some(true));
    assert_eq!(
        ActionValue::Axis(crate::AxisValue::POSITIVE).as_axis(),
        Some(crate::AxisValue::POSITIVE)
    );
    assert_eq!(
        ActionValue::axis2d(nara_core::Vec2::X).as_axis_2d(),
        Some(nara_core::Vec2::X)
    );
    Ok(())
}

#[test]
fn steady_fixed_input_reuses_ordered_values_and_invalidates_after_restore_or_pulse() {
    let seat = InputSeatId::PRIMARY;
    let gameplay = ActionContext::gameplay();
    let menu = ActionContext::try_from("menu").unwrap();
    let confirm = ActionId::try_from("confirm").unwrap();
    let wait = ActionId::try_from("wait").unwrap();
    let snapshot = RecordedActions::from_parts(
        [
            (seat, wait.clone(), gameplay.clone(), ActionValue::pressed()),
            (seat, confirm.clone(), menu.clone(), ActionValue::pressed()),
        ],
        [],
        [(seat, wait, gameplay.clone(), 0.5)],
    )
    .unwrap();
    let mut live = ActionState::default();
    live.load_recorded(&snapshot);
    let steady = live.take_fixed_input().unwrap();
    assert_eq!(steady.held()[0].2, gameplay);
    assert_eq!(steady.progress(), snapshot.progress());
    assert!(Arc::ptr_eq(&steady, &live.take_fixed_input().unwrap()));
    assert_eq!(
        live.context_actions(&menu).collect::<Vec<_>>(),
        [(&confirm, ActionValue::pressed())]
    );
    assert!(live.value_in(&menu, "wait").is_none());

    let mut fixed = FixedActionState::default();
    fixed.capture_live(&mut live, 1).unwrap();
    assert_eq!(fixed.snapshot(), *steady);
    fixed.restore(&RecordedActions::default());
    fixed.capture_live(&mut live, 2).unwrap();
    assert_eq!(fixed.snapshot(), *steady);

    let pulse: ActionId = "jump".parse().unwrap();
    assert!(live.pulse(VirtualActionPulse::new(seat, pulse)));
    fixed.capture_live(&mut live, 3).unwrap();
    assert!(fixed.just_pressed("jump"));
    assert_eq!(fixed.snapshot().continuous(), steady.held());
    fixed.capture_live(&mut live, 4).unwrap();
    assert_eq!(fixed.snapshot(), *steady);
    assert!(Arc::ptr_eq(&steady, &live.take_fixed_input().unwrap()));
}

#[test]
fn pending_fixed_input_overflow_preserves_held_actions_and_future_edges() {
    let seat = InputSeatId::PRIMARY;
    let gameplay = ActionContext::gameplay();
    let run = ActionId::try_from("run").unwrap();
    let pulse = ActionId::try_from("dash").unwrap();
    let snapshot = RecordedActions::from_parts(
        [(seat, run.clone(), gameplay.clone(), ActionValue::pressed())],
        [],
        [],
    )
    .unwrap();
    let mut live = ActionState::default();
    live.load_recorded(&snapshot);
    live.track_fixed_input(true);

    for _ in 0..=MAX_FIXED_EDGES {
        assert!(live.pulse(VirtualActionPulse::new(seat, pulse.clone())));
    }

    let mut fixed = FixedActionState::default();
    assert!(matches!(
        fixed.capture_live(&mut live, 1),
        Err(PendingInputLimitExceeded(1))
    ));
    // Live held state and fixed-edge tracking must survive overflow without a full reset.
    assert!(live.value_in(&gameplay, "run").is_some());

    fixed.capture_live(&mut live, 2).unwrap();
    assert!(fixed.pressed("run"));
    assert!(!fixed.just_pressed("dash"));

    assert!(live.pulse(VirtualActionPulse::new(seat, pulse)));
    fixed.capture_live(&mut live, 3).unwrap();
    assert!(fixed.pressed("run"));
    assert!(fixed.just_pressed("dash"));
}
