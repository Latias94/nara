use super::*;

#[test]
fn scripted_escape_records_and_replays() -> GameResult<()> {
    verify_replay()
}

#[test]
fn held_keys_survive_a_frame_without_a_fixed_tick_and_pause_freezes_the_jump() -> GameResult<()> {
    use ButtonTransitionPhase::{Pressed, Released};
    use KeyCode::{ArrowUp, Escape, Space};

    let mut app = headless_app()?;
    step(&mut app, 12)?;
    let player = app.world().resource::<Run>().actors.player;
    send_key(&mut app, ArrowUp, Pressed)?;
    step(&mut app, 1)?;
    assert!(app.world().resource::<Run>().running);
    assert!(pose(&app, player)?.translation.z < START.z);

    send_key(&mut app, ArrowUp, Released)?;
    send_key(&mut app, Space, Pressed)?;
    let before_jump = pose(&app, player)?;
    app.update_with_delta(Duration::ZERO)?;
    assert_eq!(pose(&app, player)?, before_jump);
    step(&mut app, 1)?;
    let airborne = pose(&app, player)?;
    assert!(airborne.translation.y > before_jump.translation.y);
    assert!(!app.world().resource::<Run>().grounded);

    send_key(&mut app, Escape, Pressed)?;
    app.update_with_delta(Duration::ZERO)?;
    step(&mut app, 4)?;
    assert!(app.world().resource::<Run>().paused);
    assert_eq!(pose(&app, player)?, airborne);

    send_key(&mut app, Escape, Released)?;
    step(&mut app, 1)?;
    send_key(&mut app, Escape, Pressed)?;
    step(&mut app, 1)?;
    assert!(!app.world().resource::<Run>().paused);
    assert!(pose(&app, player)?.translation.y > airborne.translation.y);
    Ok(())
}

#[test]
fn restart_after_escape_restores_the_same_actors_and_colliders() -> GameResult<()> {
    use ButtonTransitionPhase::{Pressed, Released};

    let mut app = headless_app()?;
    prove_route(&mut app)?;
    let actors = app.world().resource::<Run>().actors;
    send_key(&mut app, KeyCode::KeyW, Released)?;
    send_key(&mut app, KeyCode::KeyR, Pressed)?;
    step(&mut app, 1)?;

    let world = app.world();
    let run = world.resource::<Run>();
    assert_eq!(run.phase, Phase::FindCell);
    assert_eq!(run.actors.player, actors.player);
    assert_eq!(run.actors.gate, actors.gate);
    assert_eq!(run.actors.cell, actors.cell);
    assert!(!run.paused);
    assert!(run.pulse.is_none());
    let physics = world.resource::<PhysicsWorld3d>();
    assert_eq!(physics.body_pose(actors.player).unwrap().translation, START);
    assert!(
        physics
            .body_pose(actors.gate)
            .unwrap()
            .translation
            .abs_diff_eq(GATE_CENTER, 0.001)
    );
    assert!(physics.contains_joint(actors.gate));
    assert_eq!(
        world.get::<Joint3d>(actors.gate).unwrap().kind,
        JointKind3d::Fixed
    );
    assert!(
        physics
            .colliders()
            .any(|collider| collider.entity == actors.cell && collider.sensor)
    );
    Ok(())
}
