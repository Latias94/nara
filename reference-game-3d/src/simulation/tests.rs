use nara::{
    asset::{
        NpakEntryKind, RuntimeAssetMode,
        source::{MemoryAssetSource, asset_id_path},
    },
    ecs::With,
    prelude::{
        AssetAppExt, NavAgent3d, NavMeshAsset, RenderTarget, RuntimeAssetSource, SpringArmCamera3d,
    },
};

use crate::{
    drone::{self, MaintenanceDrone},
    presentation::{self, OutlineGeometry},
};

use super::*;

#[test]
fn scripted_escape_records_and_replays() -> GameResult<()> {
    verify_replay(&crate::test_support::cooked_room()?)
}

fn test_app() -> GameResult<App> {
    headless_app(&crate::test_support::cooked_room()?)
}

#[test]
fn held_keys_survive_a_frame_without_a_fixed_tick_and_pause_freezes_the_jump() -> GameResult<()> {
    use ButtonTransitionPhase::{Pressed, Released};
    use KeyCode::{ArrowUp, Escape, Space};

    let mut app = test_app()?;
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

    let mut app = test_app()?;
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

#[test]
fn survey_camera_clears_the_gate_at_golden_checkpoints() -> GameResult<()> {
    let mut app = test_app()?;
    let camera = presentation::install_camera(&mut app, RenderTarget::PrimaryWindow)?;
    let actors = app.world().resource::<Run>().actors;
    step(&mut app, 1)?;

    for (x, z) in [(0.0, -0.5), (0.0, -1.794), (1.7, -1.5), (0.0, -4.917)] {
        if z < GATE_CENTER.z {
            // The escape checkpoint is on the far side of the open hinge.
            app.world_mut()?.resource_mut::<Run>().phase = Phase::ChargeGate;
            send_key(&mut app, KeyCode::KeyF, ButtonTransitionPhase::Pressed)?;
            step(&mut app, 100)?;
            assert!((pose(&app, actors.gate)?.rotation * Vec3::X).z < -0.9);
        }
        let checkpoint = Vec3::new(x, 0.851, z);
        app.world_mut()?
            .entity_mut(actors.player)
            .insert((Transform3d::from_translation(checkpoint), Teleport3d));
        step(&mut app, 1)?;

        let world = app.world();
        let physics = world.resource::<PhysicsWorld3d>();
        let player = physics.body_pose(actors.player).unwrap().translation;
        assert!(player.abs_diff_eq(checkpoint, 0.01), "{player:?}");
        let arm = world.get::<SpringArmCamera3d>(camera).unwrap();
        let collision = arm.collision.unwrap();
        let sphere = Collider3d::Sphere {
            radius: collision.radius,
        };
        let pivot = player + arm.pivot_offset;
        let sweep_start = PhysicsPose3d::new(pivot, Quat::IDENTITY);
        let filter = PhysicsQueryFilter3d {
            exclude: Some(actors.player),
            ..Default::default()
        };
        let camera_position = pose(&app, camera)?.translation;
        let displacement = camera_position - pivot;
        assert!(
            displacement.dot(arm.offset.normalize()) > PLAYER_RADIUS,
            "arm collapsed at {checkpoint:?}: {displacement:?}"
        );
        assert!(
            displacement
                .normalize()
                .abs_diff_eq(arm.offset.normalize(), 1e-4)
        );
        assert!(
            physics
                .cast_shape(&sphere, sweep_start, displacement, filter)?
                .is_none(),
            "camera crossed solid geometry at {checkpoint:?}"
        );

        if z > GATE_CENTER.z {
            assert!(camera_position.z > GATE_CENTER.z + GATE_HALF.z);
        }
    }
    Ok(())
}

fn install_test_patrol(app: &mut App) -> GameResult<Entity> {
    // The three stops bound a flat patrol deck. Load it through the normal cooked NNAV path.
    let mesh = NavMeshAsset::new(
        drone::STOPS.map(|point| point.with_y(0.06)).to_vec(),
        vec![[0, 1, 2]],
    )?;
    let id = drone::VAULT_NAV.parse()?;
    let mut files = MemoryAssetSource::new();
    files.insert(&asset_id_path(id), mesh.encode_cooked())?;
    app.set_asset_source(RuntimeAssetSource::from_memory_with_kinds(
        RuntimeAssetMode::Cooked,
        files,
        [(id, NpakEntryKind::NavMesh)],
    ))?;
    drone::install(app)?;
    let world = app.world_mut()?;
    let (entity, role) = world
        .query_filtered::<(Entity, &OutlineGeometry), With<MaintenanceDrone>>()
        .single(world)?;
    assert!(matches!(role, OutlineGeometry::Occluder));
    Ok(entity)
}

fn patrol_state(app: &App, drone: Entity) -> (Transform3d, Vec<Vec3>) {
    let world = app.world();
    (
        *world.get::<Transform3d>(drone).unwrap(),
        world.get::<NavAgent3d>(drone).unwrap().remaining().to_vec(),
    )
}

#[test]
fn restart_resets_camera_and_patrol_in_the_same_fixed_tick() -> GameResult<()> {
    let mut app = test_app()?;
    let camera = presentation::install_camera(&mut app, RenderTarget::PrimaryWindow)?;
    let drone = install_test_patrol(&mut app)?;
    let player = app.world().resource::<Run>().actors.player;
    let initial = patrol_state(&app, drone);
    step(&mut app, 1)?;
    let first_step = patrol_state(&app, drone);
    let initial_camera = pose(&app, camera)?.translation;

    // Aim the arm into the near wall so a stale extension distance is observable on restart.
    let against_wall = Vec3::new(0.0, START.y, 5.98);
    app.world_mut()?
        .entity_mut(player)
        .insert((Transform3d::from_translation(against_wall), Teleport3d));
    step(&mut app, 150)?;
    let second_leg = patrol_state(&app, drone);
    assert_ne!(second_leg.1, first_step.1);
    let arm = app.world().get::<SpringArmCamera3d>(camera).unwrap();
    let pivot = pose(&app, player)?.translation + arm.pivot_offset;
    assert!((0.01..0.4).contains(&pose(&app, camera)?.translation.distance(pivot)));

    send_key(&mut app, KeyCode::Escape, ButtonTransitionPhase::Pressed)?;
    step(&mut app, 1)?;
    assert!(app.world().resource::<Run>().paused);
    assert_eq!(patrol_state(&app, drone), second_leg);
    send_key(&mut app, KeyCode::KeyR, ButtonTransitionPhase::Pressed)?;
    step(&mut app, 1)?;
    assert_eq!(pose(&app, player)?.translation, START);
    assert!(
        pose(&app, camera)?
            .translation
            .abs_diff_eq(initial_camera, 1e-4)
    );
    assert_eq!(patrol_state(&app, drone), initial);
    step(&mut app, 1)?;
    assert_eq!(patrol_state(&app, drone), first_step);
    step(&mut app, 150)?;
    assert_eq!(patrol_state(&app, drone), second_leg);
    Ok(())
}

#[test]
fn patrol_repeats_each_leg_across_different_host_frame_rates() -> GameResult<()> {
    let mut exact = test_app()?;
    let exact_drone = install_test_patrol(&mut exact)?;
    let mut batched = test_app()?;
    let batched_drone = install_test_patrol(&mut batched)?;
    let mut destinations = Vec::new();
    // At 60 Hz these batches cover a full lap and the beginning of the next.
    for _ in 0..170 {
        step(&mut exact, 3)?;
        assert_eq!(batched.update_with_delta(STEP * 3)?.status.fixed_steps, 3);
        let state = patrol_state(&exact, exact_drone);
        assert_eq!(state, patrol_state(&batched, batched_drone));
        if let Some(&next) = state.1.last()
            && destinations.last() != Some(&next)
        {
            destinations.push(next);
        }
    }
    let [a, b, c] = drone::STOPS.map(|point| point.with_y(0.06));
    assert_eq!(destinations, [b, c, a, b]);
    Ok(())
}
