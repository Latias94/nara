use std::time::Duration;

mod fields;

use nara_core::EntityUuid;
use nara_input::{
    ActionContext, ActionEdge, ActionId, ActionPhase, ActionValue, InputSeatId, RecordedActions,
};
use nara_net::rollback::RollbackWorldRunner;
use nara_scene_data::EntityIdentity;

#[cfg(feature = "physics-3d")]
mod three_d;
#[cfg(feature = "physics-2d")]
mod two_d;

#[cfg(all(
    feature = "physics-2d",
    feature = "physics-3d",
    feature = "nav-2d",
    feature = "nav-3d"
))]
#[test]
fn unified_spatial_schedule_runs_both_physics_and_navigation_dimensions() {
    use nara_app::{App, CoreStage, StartupStage};
    use nara_asset::AssetPlugin;
    use nara_ecs::bevy_ecs::schedule::{LogLevel, ScheduleBuildSettings};
    use nara_nav::{Nav2dPlugin, Nav3dPlugin};
    use nara_physics2d::{Collider2d, Physics2dPlugin, PhysicsWorld2d};
    use nara_physics3d::{Collider3d, Physics3dPlugin, PhysicsWorld3d};
    use nara_scene_data::spatial::{
        FloatingOrigin3d, SpatialPlugin, Transform, WorldOriginOffset3d, WorldOriginRebase,
    };

    let mut app = App::new();
    app.add_plugins((
        AssetPlugin,
        SpatialPlugin,
        Nav2dPlugin,
        Nav3dPlugin,
        Physics2dPlugin,
        Physics3dPlugin,
    ))
    .unwrap();
    let strict = ScheduleBuildSettings {
        ambiguity_detection: LogLevel::Error,
        ..Default::default()
    };
    app.set_schedule_build_settings(StartupStage::Scene, strict.clone())
        .unwrap();
    app.set_schedule_build_settings(WorldOriginRebase, strict.clone())
        .unwrap();
    for stage in [
        CoreStage::FixedUpdate,
        CoreStage::PostUpdate,
        CoreStage::Extract,
    ] {
        app.set_schedule_build_settings(stage, strict.clone())
            .unwrap();
        let report = app.inspect_schedule(stage).unwrap();
        assert!(report.ambiguities.is_empty(), "{report:#?}");
    }
    for report in [
        app.inspect_schedule(StartupStage::Scene).unwrap(),
        app.inspect_schedule(WorldOriginRebase).unwrap(),
    ] {
        assert!(report.ambiguities.is_empty(), "{report:#?}");
    }
    let world = app.world_mut().unwrap();
    world.spawn((FloatingOrigin3d, Transform::from_xyz(4096.0, 0.0, 0.0)));
    let flat = world
        .spawn((Collider2d::circle(0.5), Transform::from_xy(4099.0, 0.0)))
        .id();
    let solid = world
        .spawn((
            Collider3d::sphere(0.5),
            Transform::from_xyz(4096.0, 0.0, 7.0),
        ))
        .id();
    app.update_with_delta(STEP).unwrap();
    app.step_fixed(STEP).unwrap();
    let world = app.world();
    assert_eq!(world.resource::<WorldOriginOffset3d>().generation, 1);
    assert_eq!(
        world
            .resource::<PhysicsWorld2d>()
            .body_pose(flat)
            .unwrap()
            .translation
            .x,
        3.0
    );
    assert_eq!(
        world
            .resource::<PhysicsWorld3d>()
            .body_pose(solid)
            .unwrap()
            .translation
            .z,
        7.0
    );
}

const STEP: Duration = Duration::from_millis(16);
const LOCAL: InputSeatId = InputSeatId::PRIMARY;
const REMOTE: InputSeatId = InputSeatId::new(1);
const TOTAL: u64 = 84;
const LAG: u64 = 6;

fn identity(index: u8) -> EntityIdentity {
    EntityIdentity(
        format!("82bc724e-c7c9-4864-a510-fd10a305e7{index:02x}")
            .parse::<EntityUuid>()
            .unwrap(),
    )
}

fn short_session(app: nara_app::App) -> crate::scenario::Scenario {
    let config = crate::scenario::setup(STEP, 2, 8, 0);
    crate::scenario::Scenario::start(config, RollbackWorldRunner::new(app).unwrap()).unwrap()
}

fn correction(name: &str) -> RecordedActions {
    RecordedActions::from_parts(
        [(
            REMOTE,
            ActionId::new(name).unwrap(),
            ActionContext::gameplay(),
            ActionValue::pressed(),
        )],
        [],
        [],
    )
    .unwrap()
}

fn inputs(seat: InputSeatId, tick: u64) -> RecordedActions {
    let drive = if seat == LOCAL {
        (14..38).contains(&tick)
    } else {
        (27..49).contains(&tick)
    };
    let shove = if seat == LOCAL {
        tick == 24
    } else {
        tick == 35
    };
    let action = |name: &str| ActionId::new(name).unwrap();
    RecordedActions::from_parts(
        drive.then(|| {
            (
                seat,
                action("drive"),
                ActionContext::gameplay(),
                ActionValue::pressed(),
            )
        }),
        shove.then(|| ActionEdge {
            seat,
            action: action("shove"),
            context: ActionContext::gameplay(),
            phase: ActionPhase::Started,
            value: ActionValue::pressed(),
            binding: None,
        }),
        [],
    )
    .unwrap()
}

fn compare_timeline(
    lockstep: RollbackWorldRunner,
    delayed: RollbackWorldRunner,
    mut observe_lockstep: impl FnMut(u64, &nara_ecs::World),
) -> (crate::scenario::Scenario, crate::scenario::Scenario) {
    let config = crate::scenario::setup(STEP, 2, 16, 0);
    let mut lockstep = crate::scenario::Scenario::start(config, lockstep).unwrap();
    let mut delayed = crate::scenario::Scenario::start(config, delayed).unwrap();
    let mut corrections = Vec::new();
    let mut divergent_predictions = 0;
    let mut samples = std::collections::VecDeque::new();
    for frame in 1..=TOTAL + LAG {
        if frame <= TOTAL {
            let tick = frame;
            let local = inputs(LOCAL, frame);
            lockstep
                .confirm_batch([
                    (LOCAL, tick, local.clone()),
                    (REMOTE, tick, inputs(REMOTE, frame)),
                ])
                .unwrap();
            delayed.confirm(LOCAL, tick, local).unwrap();
            lockstep.step().unwrap();
            samples.push_back(delayed.step().unwrap());
            observe_lockstep(frame, lockstep.app().world());
        }
        if frame > LAG {
            let tick = frame - LAG;
            let expected = lockstep.settled(tick).unwrap();
            assert_eq!(
                delayed.verify(tick, expected),
                reelback_core::DigestVerifyOutcome::MissingLocalEntry
            );
            if let Some(start) = delayed.confirm(REMOTE, tick, inputs(REMOTE, tick)).unwrap() {
                corrections.push(start);
            }
            assert_eq!(
                delayed.settled(tick),
                Some(expected),
                "simulation differs at {tick:?}"
            );
            assert_eq!(
                delayed.verify(tick, expected),
                reelback_core::DigestVerifyOutcome::Match
            );
            divergent_predictions += usize::from(samples.pop_front().unwrap() != expected);
        }
    }
    assert_eq!(corrections, [27, 35, 49]);
    assert!(divergent_predictions > 0);
    assert_eq!(delayed.committed(), TOTAL);
    assert_eq!(delayed.core.status(), reelback_core::SessionStatus::Running);
    (lockstep, delayed)
}
