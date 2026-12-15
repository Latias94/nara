#![cfg(all(
    feature = "rollback",
    any(feature = "physics-2d", feature = "physics-3d")
))]

use std::time::Duration;

#[path = "physics_rollback/fields.rs"]
mod fields;

use nara_core::EntityUuid;
use nara_input::{
    ActionContext, ActionEdge, ActionId, ActionPhase, ActionValue, InputSeatId, RecordedActions,
};
use nara_net::{
    NetTick,
    rollback::{RollbackConfig, RollbackSession, RollbackWorldRunner},
};
use nara_scene_data::EntityIdentity;

#[cfg(feature = "physics-3d")]
#[path = "physics_rollback/three_d.rs"]
mod three_d;
#[cfg(feature = "physics-2d")]
#[path = "physics_rollback/two_d.rs"]
mod two_d;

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

fn short_session(app: nara_app::App) -> RollbackSession {
    let config = RollbackConfig {
        fixed_dt: STEP,
        max_rollback_ticks: 8,
        input_delay_ticks: 0,
        seat_count: 2,
    };
    RollbackSession::new(config, RollbackWorldRunner::new(app).unwrap()).unwrap()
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
) -> (RollbackSession, RollbackSession) {
    let config = RollbackConfig {
        fixed_dt: STEP,
        max_rollback_ticks: 16,
        input_delay_ticks: 0,
        seat_count: 2,
    };
    let mut lockstep = RollbackSession::new(config, lockstep).unwrap();
    let mut delayed = RollbackSession::new(config, delayed).unwrap();
    let mut corrections = Vec::new();
    let mut divergent_predictions = 0;
    for frame in 1..=TOTAL + LAG {
        if frame <= TOTAL {
            let tick = NetTick(frame);
            let local = inputs(LOCAL, frame);
            lockstep
                .submit_inputs([
                    (LOCAL, tick, local.clone()),
                    (REMOTE, tick, inputs(REMOTE, frame)),
                ])
                .unwrap();
            delayed.submit_input(LOCAL, tick, local).unwrap();
            lockstep.advance().unwrap();
            delayed.advance().unwrap();
            observe_lockstep(frame, lockstep.app().world());
        }
        if frame > LAG {
            let tick = NetTick(frame - LAG);
            let expected = lockstep.digest_record(tick).unwrap().confirmed.unwrap();
            delayed
                .receive_authoritative_digest(tick, expected)
                .unwrap();
            if let Some(start) = delayed
                .submit_input(REMOTE, tick, inputs(REMOTE, tick.0))
                .unwrap()
            {
                corrections.push(start);
            }
            let record = delayed.digest_record(tick).unwrap();
            assert_eq!(
                record.confirmed,
                Some(expected),
                "simulation differs at {tick:?}"
            );
            assert_eq!(record.authoritative, Some(expected));
            divergent_predictions +=
                usize::from(record.predicted.is_some_and(|digest| digest != expected));
        }
    }
    assert_eq!(corrections, [NetTick(27), NetTick(35), NetTick(49)]);
    assert!(divergent_predictions > 0);
    assert_eq!(delayed.confirmed_through(), NetTick(TOTAL));
    assert_eq!(delayed.desync(), None);
    (lockstep, delayed)
}
